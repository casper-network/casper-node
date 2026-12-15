mod config;
mod event;
mod evm_nonce_cache;
mod in_flight;
mod metrics;
#[cfg(test)]
mod tests;

use std::{
    collections::{btree_map, hash_map, BTreeMap, BTreeSet, HashMap, HashSet, VecDeque},
    convert::TryInto,
    iter::FromIterator,
    mem,
    sync::Arc,
};

use datasize::DataSize;
use futures::FutureExt;
use itertools::Itertools;
use prometheus::Registry;
use smallvec::smallvec;
use tracing::{debug, error, info, warn};

use casper_storage::data_access_layer::{QueryRequest, QueryResult};
use casper_types::{
    evm, Block, BlockV2, Chainspec, Digest, DisplayIter, EraId, EvmAddr, Key, StoredValue,
    TimeDiff, Timestamp, Transaction, TransactionHash, TransactionId, AUCTION_LANE_ID,
    INSTALL_UPGRADE_LANE_ID, MINT_LANE_ID,
};

use crate::{
    components::{
        consensus::{ClContext, ProposedBlock},
        Component, ComponentState, InitializedComponent,
    },
    effect::{
        announcements::TransactionBufferAnnouncement,
        requests::{StorageRequest, TransactionBufferRequest},
        EffectBuilder, EffectExt, Effects,
    },
    fatal,
    reactor::main_reactor::MainEvent,
    storage::Storage,
    types::{
        appendable_block::{AddError, AppendableBlock},
        may_reserve, AccountAddress, FinalizedBlock, InvalidProposalError, NonceChain, NonceUse,
        ProposedReservation, ProposedReservations, TransactionFootprint, TransactionReservation,
    },
    NodeRng,
};
pub(crate) use config::Config;
pub(crate) use event::{Event, EvmNonceWrites};
use event::{FetchedNonces, ProposalCheck};
use evm_nonce_cache::{EvmNonceCache, ExecutedTip};
use in_flight::{Conflict, InFlightReservations};

use crate::effect::{requests::ContractRuntimeRequest, Responder};
use metrics::Metrics;

const COMPONENT_NAME: &str = "transaction_buffer";

/// A group of proposable transactions which `appendable_block` draws from round-robin.
///
/// Non-EVM transactions are grouped by payload hash. EVM transactions are grouped by sender and
/// ordered by nonce. An account may be in flight for only one transaction at a time, so a proposal
/// takes at most one transaction of each sender, the one with its lowest nonce: of senders
/// `A = [a1, a2, a3]` and `B = [b1, b2, b3]`, only `a1, b1` are proposed.
///
/// An EVM transaction is only proposed if it is valid at its position in the block:
///
/// * Its sender's account, the only one it reserves, may not be reserved by another in-flight
///   transaction (see [`InFlightReservations`]), whatever the nonces. The account's nonce can't be
///   known until that transaction's block has executed.
/// * Its sender's account may not be reserved by a transaction placed earlier in the block.
/// * Its nonce must be its sender's next one: the sender's nonce in the state of the highest
///   executed block (see [`EvmNonceCache`]), advanced past the EVM transactions placed earlier in
///   the block (see [`NonceChain`]). Block validation checks the same. Its authorizations' nonces
///   are not checked: as in Ethereum, execution skips those which aren't their authorities' next.
///
/// A transaction failing this because one of its nonces is already consumed can never be valid
/// again and is marked dead. Otherwise the rest of its sender's run is left out of this proposal,
/// since it could not follow on from it.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
enum ProposalBucket {
    Payload(Digest),
    EvmSender(evm::Address),
}

/// Whether an EVM transaction can be added to a proposal at its current position.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum EvmProposability {
    Proposable,
    /// One of its nonces is already consumed in the state of the highest executed block, so it can
    /// never be valid again.
    Consumed,
    /// One of its nonces is consumed by an EVM transaction placed earlier in the block, e.g. one
    /// with the same sender and nonce.
    Superseded,
    /// It could become proposable later, but not at this position.
    NotNow,
}

#[derive(DataSize, Debug)]
pub(crate) struct TransactionBuffer {
    state: ComponentState,
    cfg: Config,
    chainspec: Arc<Chainspec>,
    // Keeps track of all transactions the buffer is currently aware of.
    //
    // `hold` and `dead` are used to filter it on demand as necessary.
    //
    // The timestamp is the time when the transaction expires.
    // Expired items are removed via a self-perpetuating expire event.
    buffer: HashMap<TransactionHash, (Timestamp, Option<TransactionFootprint>)>,
    // When a maybe-block is in flight, we pause inclusion of the transactions within it in other
    // proposed blocks. If the maybe-block becomes an actual block the transaction hashes will get
    // put to self.dead, otherwise, the hold will be released and the transactions will become
    // eligible to propose again.
    hold: BTreeMap<Timestamp, HashSet<TransactionHash>>,
    // Transaction hashes that should not be proposed, ever.
    dead: HashSet<TransactionHash>,
    // The resources reserved by transactions in flight.
    in_flight: InFlightReservations,
    // The heights of blocks this node saw finalized which have not executed yet. When such a block
    // executes, each of its EVM transactions must still hold its sender's account.
    finalized_heights: BTreeSet<u64>,
    // EVM account nonces in the state of the highest executed block.
    evm_nonce_cache: EvmNonceCache,
    prices: BTreeMap<EraId, u8>,
    #[data_size(skip)]
    metrics: Metrics,
}

impl TransactionBuffer {
    /// Create a transaction buffer.
    pub(crate) fn new(
        chainspec: Arc<Chainspec>,
        cfg: Config,
        registry: &Registry,
    ) -> Result<Self, prometheus::Error> {
        Ok(TransactionBuffer {
            state: ComponentState::Uninitialized,
            cfg,
            chainspec,
            buffer: HashMap::new(),
            hold: BTreeMap::new(),
            dead: HashSet::new(),
            in_flight: InFlightReservations::default(),
            finalized_heights: BTreeSet::new(),
            evm_nonce_cache: EvmNonceCache::new(
                cfg.evm_nonce_cache_capacity,
                cfg.evm_nonce_cache_eviction_policy,
            ),
            prices: BTreeMap::new(),
            metrics: Metrics::new(registry)?,
        })
    }

    pub(crate) fn initialize_component(
        &mut self,
        effect_builder: EffectBuilder<MainEvent>,
        storage: &Storage,
    ) -> Option<Effects<MainEvent>> {
        if <Self as InitializedComponent<MainEvent>>::is_uninitialized(self) {
            info!(
                "pending initialization of {}",
                <Self as Component<MainEvent>>::name(self)
            );
            <Self as InitializedComponent<MainEvent>>::set_state(
                self,
                ComponentState::Initializing,
            );
            let blocks = match storage.read_blocks_for_replay_protection() {
                Ok(blocks) => blocks,
                Err(err) => {
                    return Some(
                        fatal!(
                            effect_builder,
                            "fatal block store error when attempting to read highest blocks: {}",
                            err
                        )
                        .ignore(),
                    );
                }
            };
            debug!(
                blocks = ?blocks.iter().map(Block::height).collect_vec(),
                "TransactionBuffer: initialization"
            );
            info!("initialized {}", <Self as Component<MainEvent>>::name(self));
            let event = Event::Initialize(blocks);
            return Some(smallvec![async {
                smallvec![MainEvent::TransactionBuffer(event)]
            }
            .boxed()]);
        }
        if <Self as InitializedComponent<MainEvent>>::is_fatal(self) {
            return Some(
                fatal!(
                    effect_builder,
                    "{} failed to initialize",
                    <Self as Component<MainEvent>>::name(self)
                )
                .ignore(),
            );
        }
        None
    }

    /// Manages cache ejection.
    fn expire<REv>(&mut self, effect_builder: EffectBuilder<REv>) -> Effects<Event>
    where
        REv: From<Event> + From<TransactionBufferAnnouncement> + Send,
    {
        let now = Timestamp::now();
        let (buffer, mut freed): (HashMap<_, _>, _) = mem::take(&mut self.buffer)
            .into_iter()
            .partition(|(_, (expiry_time, _))| *expiry_time >= now);

        if !freed.is_empty() {
            info!("TransactionBuffer: purging {} transaction(s)", freed.len());
        }

        // clear expired transaction from all holds, then clear any entries that have no items
        // remaining
        self.hold.iter_mut().for_each(|(_, held_transactions)| {
            held_transactions.retain(|transaction_hash| !freed.contains_key(transaction_hash));
        });
        self.hold.retain(|_, remaining| !remaining.is_empty());

        // retain all those in `dead` which are not in `freed`, at the same time reducing `freed` to
        // only those entries not also in `dead` - i.e. transactions which expired without being
        // included in a block
        self.dead
            .retain(|transaction_hash| freed.remove(transaction_hash).is_none());
        self.buffer = buffer;

        if !freed.is_empty() {
            info!(
                "TransactionBuffer: expiring without executing {} transaction(s)",
                freed.len()
            );
            debug!(
                "TransactionBuffer: expiring without executing {}",
                DisplayIter::new(freed.keys())
            );
        }

        if let Some(era_id) = self.prices.keys().max() {
            let updated = self
                .prices
                .clone()
                .into_iter()
                .filter(|(price_era_id, _)| price_era_id.successor() >= *era_id)
                .collect();

            self.prices = updated;
        }

        let mut effects = effect_builder
            .announce_expired_transactions(freed.keys().cloned().collect())
            .ignore();
        effects.extend(
            effect_builder
                .set_timeout(self.cfg.expiry_check_interval().into())
                .event(move |_| Event::Expire),
        );
        self.update_all_metrics();
        effects
    }

    fn register_transaction_gossiped<REv>(
        transaction_id: TransactionId,
        effect_builder: EffectBuilder<REv>,
    ) -> Effects<Event>
    where
        REv: From<Event> + From<StorageRequest> + Send,
    {
        debug!(%transaction_id, "TransactionBuffer: registering gossiped transaction");
        async move {
            let maybe_transaction = effect_builder.get_stored_transaction(transaction_id).await;
            let maybe_subjective_expiration_data = effect_builder
                .get_subjective_expiration_data(transaction_id.transaction_hash())
                .await;
            (maybe_transaction, maybe_subjective_expiration_data)
        }
        .event(
            move |(maybe_transaction, maybe_subjective_expiration_data)| {
                Event::StoredTransaction(
                    transaction_id,
                    maybe_transaction.map(Box::new),
                    maybe_subjective_expiration_data,
                )
            },
        )
    }

    fn handle_get_appendable_block<REv>(
        &mut self,
        effect_builder: EffectBuilder<REv>,
        timestamp: Timestamp,
        era_id: EraId,
        request_expiry: Timestamp,
        responder: Responder<AppendableBlock>,
    ) -> Effects<Event>
    where
        REv: From<ContractRuntimeRequest> + Send,
    {
        if !self.prices.contains_key(&era_id) {
            info!("Empty prices field, requesting gas price from contract runtime");
            return effect_builder
                .get_current_gas_price(era_id)
                .event(move |maybe_gas_price| {
                    Event::GetGasPriceResult(
                        maybe_gas_price,
                        era_id,
                        timestamp,
                        request_expiry,
                        responder,
                    )
                });
        }

        self.appendable_block_with_evm_nonces(
            effect_builder,
            timestamp,
            era_id,
            request_expiry,
            responder,
        )
    }

    /// Responds with a proposal, after reading from global state the nonces of the accounts of
    /// proposable EVM transactions which are not cached.
    fn appendable_block_with_evm_nonces<REv>(
        &mut self,
        effect_builder: EffectBuilder<REv>,
        timestamp: Timestamp,
        era_id: EraId,
        request_expiry: Timestamp,
        responder: Responder<AppendableBlock>,
    ) -> Effects<Event>
    where
        REv: From<ContractRuntimeRequest> + Send,
    {
        if let (Some(gas_price), Some(tip)) = (
            self.prices.get(&era_id).copied(),
            self.evm_nonce_cache.tip(),
        ) {
            let accounts = self.proposable_evm_accounts(gas_price, timestamp);
            let missing = self.evm_nonce_cache.missing(&accounts);
            if !missing.is_empty() && Timestamp::now() < request_expiry {
                return fetch_evm_nonces(effect_builder, tip, missing).event(move |nonces| {
                    Event::AppendableBlockEvmNoncesFetched {
                        tip,
                        nonces,
                        timestamp,
                        era_id,
                        request_expiry,
                        responder,
                    }
                });
            }
        }
        responder
            .respond(self.appendable_block(timestamp, era_id, request_expiry))
            .ignore()
    }

    /// Records the reservations of the transactions of a proposal at `proposal_timestamp`, or of
    /// the finalized block at `finalized_height`.
    ///
    /// Transactions whose bodies the buffer doesn't hold are read from storage first, e.g. after a
    /// restart, when the consensus protocol replays the proposals it had accepted.
    fn reserve_transactions<REv>(
        &mut self,
        effect_builder: EffectBuilder<REv>,
        proposal_timestamp: Timestamp,
        finalized_height: Option<u64>,
        transaction_hashes: Vec<TransactionHash>,
    ) -> Effects<Event>
    where
        REv: From<StorageRequest> + Send,
    {
        let mut missing = vec![];
        for transaction_hash in transaction_hashes {
            if self
                .in_flight
                .include(&transaction_hash, proposal_timestamp, finalized_height)
                || !self.may_be_in_flight(&transaction_hash, finalized_height)
            {
                continue;
            }
            let maybe_reservation = self
                .buffer
                .get(&transaction_hash)
                .and_then(|(_, maybe_footprint)| maybe_footprint.as_ref())
                .map(|footprint| footprint.reservation());
            match maybe_reservation {
                Some(None) => {}
                Some(Some(reservation)) => {
                    self.in_flight.reserve(
                        transaction_hash,
                        reservation,
                        proposal_timestamp,
                        finalized_height,
                    );
                }
                None if may_reserve(&transaction_hash) => missing.push(transaction_hash),
                None => {}
            }
        }
        if missing.is_empty() {
            return Effects::new();
        }
        effect_builder
            .get_transaction_reservations_from_storage(missing)
            .event(move |reservations| Event::TransactionsToReserveLoaded {
                proposal_timestamp,
                finalized_height,
                reservations,
            })
    }

    /// Records the reservations of transactions read from storage.
    fn reserve_loaded_transactions(
        &mut self,
        proposal_timestamp: Timestamp,
        finalized_height: Option<u64>,
        reservations: Vec<TransactionReservation>,
    ) {
        for TransactionReservation {
            transaction_hash,
            reservation,
        } in reservations
        {
            // The transaction's block may have executed while it was being read.
            if self
                .in_flight
                .include(&transaction_hash, proposal_timestamp, finalized_height)
                || !self.may_be_in_flight(&transaction_hash, finalized_height)
            {
                continue;
            }
            self.in_flight.reserve(
                transaction_hash,
                reservation,
                proposal_timestamp,
                finalized_height,
            );
        }
    }

    /// Returns `false` if the transaction is known not to be in flight: if in the finalized block
    /// at `finalized_height`, that block has executed; if only proposed, it is dead, i.e. has
    /// executed or can never be valid.
    fn may_be_in_flight(
        &self,
        transaction_hash: &TransactionHash,
        finalized_height: Option<u64>,
    ) -> bool {
        match finalized_height {
            Some(height) => self
                .evm_nonce_cache
                .tip()
                .is_none_or(|tip| tip.height < height),
            None => !self.dead.contains(transaction_hash),
        }
    }

    /// Forgets the cached EVM nonces, e.g. as after a restart, so that they are read from global
    /// state again.
    #[cfg(test)]
    pub(crate) fn forget_cached_evm_nonces(&mut self) {
        if let Some(tip) = self.evm_nonce_cache.tip() {
            self.evm_nonce_cache.reset_tip(tip);
        }
    }

    /// Puts the accounts of a proposed block's EVM transactions on hold, then checks the nonces.
    ///
    /// In block order, no transaction may refer to an account which is in flight, whatever the
    /// nonces, i.e. one referred to by another transaction this node considers in flight, or by an
    /// earlier transaction of the proposal, which would be in flight alongside it. Either is a
    /// `ReservationConflict`. Nor may a transaction itself be in
    /// flight for another block: at most one of the blocks including it can be finalized, and this
    /// node holds it for the one it accepted first. That is a `TransactionInFlight`. Both are
    /// subjective, so the proposal is rejected without banning its proposer.
    ///
    /// Otherwise the reservations are taken in this same step, so that no other proposal can pass
    /// this check, and this node doesn't propose a transaction, with any of the accounts. The
    /// transactions themselves are put on hold for the proposal's timestamp in the same step, so
    /// that this node doesn't propose them either while they are in flight. Both are given up
    /// again if the nonces then turn out invalid. Nonces not cached are read from global state.
    fn check_evm_reservations<REv>(
        &mut self,
        effect_builder: EffectBuilder<REv>,
        mut check: Box<ProposalCheck>,
    ) -> Effects<Event>
    where
        REv: From<ContractRuntimeRequest> + Send,
    {
        // The transaction of the proposal referring to each account so far.
        let mut proposal_users: HashMap<AccountAddress, TransactionHash> = HashMap::new();
        let mut maybe_conflict = None;
        for ProposedReservation {
            transaction_hash,
            reservation,
            ..
        } in &check.reservations
        {
            let Some(reservation) = *reservation else {
                continue;
            };
            let account = *reservation.account();
            maybe_conflict = match proposal_users.entry(account) {
                hash_map::Entry::Occupied(entry) => Some(Conflict::Account {
                    account,
                    reserved_by: *entry.get(),
                }),
                hash_map::Entry::Vacant(entry) => {
                    let _ = entry.insert(*transaction_hash);
                    None
                }
            }
            .or_else(|| {
                self.in_flight
                    .conflict(transaction_hash, reservation, check.timestamp)
            })
            .map(|conflict| match conflict {
                Conflict::Account {
                    account,
                    reserved_by,
                } => InvalidProposalError::ReservationConflict {
                    transaction_hash: *transaction_hash,
                    account,
                    reserved_by,
                },
                Conflict::Transaction { held_for } => InvalidProposalError::TransactionInFlight {
                    transaction_hash: *transaction_hash,
                    held_for,
                },
            });
            if maybe_conflict.is_some() {
                break;
            }
        }
        if let Some(conflict) = maybe_conflict {
            return self.finish_proposal_check(*check, Err(Box::new(conflict)));
        }
        let Some(first) = check.reservations.first() else {
            return self.finish_proposal_check(*check, Ok(()));
        };
        let Some(tip) = self.evm_nonce_cache.tip() else {
            let error = InvalidProposalError::EvmNonceUnavailable {
                transaction_hash: first.transaction_hash,
            };
            return self.finish_proposal_check(*check, Err(Box::new(error)));
        };
        for ProposedReservation {
            transaction_hash,
            reservation,
            ..
        } in &check.reservations
        {
            if let Some(reservation) = *reservation {
                if self
                    .in_flight
                    .take(*transaction_hash, reservation, check.timestamp)
                {
                    check.taken.push(*transaction_hash);
                }
            }
            if self.hold_transaction(check.timestamp, *transaction_hash) {
                check.held.push(*transaction_hash);
            }
        }
        self.update_all_metrics();
        // Only the accounts whose nonces the proposal consumes need their nonces checked.
        let accounts: BTreeSet<AccountAddress> = check
            .reservations
            .iter()
            .filter_map(|proposed| proposed.nonce_use)
            .map(|nonce_use| nonce_use.account)
            .collect();
        let missing = self.evm_nonce_cache.missing(&accounts);
        if missing.is_empty() {
            let result = self.check_evm_nonce_chain(&check.reservations, &HashMap::new());
            return self.finish_proposal_check(*check, result);
        }
        fetch_evm_nonces(effect_builder, tip, missing)
            .event(move |nonces| Event::ProposalEvmNoncesFetched { tip, nonces, check })
    }

    /// Responds with the result of a proposal check, giving up the reservations and holds it took
    /// if the proposal is invalid.
    ///
    /// This check is the last step of validating a proposal, so if it passes this node votes for
    /// the proposal: all of the proposal's transactions are then put on hold for its timestamp.
    fn finish_proposal_check(
        &mut self,
        check: ProposalCheck,
        mut result: Result<(), Box<InvalidProposalError>>,
    ) -> Effects<Event> {
        if result.is_ok() {
            for transaction_hash in &check.transaction_hashes {
                let _ = self.hold_transaction(check.timestamp, *transaction_hash);
            }
            self.update_all_metrics();
        }
        if let Err(error) = &mut result {
            for transaction_hash in &check.taken {
                self.in_flight.give_up(transaction_hash, check.timestamp);
            }
            self.release_held_transactions(check.timestamp, &check.held);
            // If a block at the proposal's height has already executed, e.g. the proposal itself,
            // finalized without this node's vote, the state checked against is not the one the
            // proposal builds on, so a mismatch doesn't show it to be invalid.
            if let InvalidProposalError::InvalidEvmNonce {
                transaction_hash, ..
            } = **error
            {
                if self
                    .evm_nonce_cache
                    .tip()
                    .is_some_and(|tip| tip.height >= check.height)
                {
                    **error = InvalidProposalError::EvmNonceUnavailable { transaction_hash };
                }
            }
        }
        check.responder.respond(result).ignore()
    }

    fn handle_proposal_evm_nonces_fetched<REv>(
        &mut self,
        effect_builder: EffectBuilder<REv>,
        tip: ExecutedTip,
        nonces: FetchedNonces,
        mut check: Box<ProposalCheck>,
    ) -> Effects<Event>
    where
        REv: From<ContractRuntimeRequest> + Send,
    {
        /// How often the check is restarted when a block executes while nonces are being read.
        const MAX_ATTEMPTS: u8 = 3;

        let transaction_hash = check
            .reservations
            .first()
            .map(|proposed| proposed.transaction_hash)
            .expect("nonces are only fetched for a non-empty block");
        let unavailable = InvalidProposalError::EvmNonceUnavailable { transaction_hash };

        let fetched: Option<HashMap<_, _>> = nonces
            .into_iter()
            .map(|(account, maybe_nonce)| Some((account, maybe_nonce?)))
            .collect();
        let Some(fetched) = fetched else {
            return self.finish_proposal_check(*check, Err(Box::new(unavailable)));
        };
        if !self.evm_nonce_cache.insert_fetched(
            tip,
            fetched.iter().map(|(account, nonce)| (*account, *nonce)),
        ) {
            // A block executed meanwhile, changing the reservations and the state to check
            // against: start over.
            if check.attempt + 1 < MAX_ATTEMPTS {
                for transaction_hash in mem::take(&mut check.taken) {
                    self.in_flight.give_up(&transaction_hash, check.timestamp);
                }
                check.attempt += 1;
                return self.check_evm_reservations(effect_builder, check);
            }
            return self.finish_proposal_check(*check, Err(Box::new(unavailable)));
        }
        let result = self.check_evm_nonce_chain(&check.reservations, &fetched);
        self.finish_proposal_check(*check, result)
    }

    /// Checks that a proposed block's EVM transactions, in block order, consume their accounts'
    /// next nonces, starting from the state of the highest executed block.
    ///
    /// `fetched` holds nonces just read from global state at that block, which may not all fit in
    /// the cache.
    fn check_evm_nonce_chain(
        &mut self,
        reservations: &ProposedReservations,
        fetched: &HashMap<AccountAddress, u64>,
    ) -> Result<(), Box<InvalidProposalError>> {
        let mut chain = NonceChain::default();
        for proposed in reservations {
            let Some(nonce_use) = proposed.nonce_use else {
                continue;
            };
            // The state nonce is only needed for an account no earlier transaction consumed a
            // nonce of. `fetched` only holds nonces missing from the cache.
            let state_nonce = if chain.covers(&nonce_use.account) {
                None
            } else {
                let maybe_nonce = fetched
                    .get(&nonce_use.account)
                    .copied()
                    .or_else(|| self.evm_nonce_cache.get(&nonce_use.account));
                let Some(nonce) = maybe_nonce else {
                    return Err(Box::new(InvalidProposalError::EvmNonceUnavailable {
                        transaction_hash: proposed.transaction_hash,
                    }));
                };
                Some(nonce)
            };
            chain
                .try_extend(nonce_use, |_| {
                    state_nonce.expect("state nonce is read for every uncovered account")
                })
                .map_err(|mismatch| {
                    Box::new(InvalidProposalError::InvalidEvmNonce {
                        transaction_hash: proposed.transaction_hash,
                        mismatch,
                    })
                })?;
        }
        Ok(())
    }

    /// Update buffer considering new stored transaction.
    ///
    /// For a transaction with a subjective expiration, `subjective_expiration_data` should be the
    /// timestamp and TTL this node records for it, which determine when it expires.
    fn register_transaction(
        &mut self,
        transaction: Transaction,
        subjective_expiration_data: Option<(Timestamp, TimeDiff)>,
    ) {
        let transaction_hash = transaction.hash();
        if let Err(error) = transaction.verify() {
            error!(%transaction_hash, ?error, "TransactionBuffer: invalid transaction must not be buffered");
            return;
        }

        if self
            .hold
            .values()
            .any(|ths| ths.contains(&transaction_hash))
        {
            info!(%transaction_hash, "TransactionBuffer: attempt to register already held transaction");
            return;
        }

        let footprint = match TransactionFootprint::new(
            &self.chainspec,
            &transaction,
            subjective_expiration_data,
        ) {
            Ok(footprint) => footprint,
            Err(invalid_transaction_error) => {
                error!(%transaction_hash, ?invalid_transaction_error, "TransactionBuffer: unable to created transaction footprint");
                return;
            }
        };
        let expiry_time = footprint.timestamp().saturating_add(footprint.ttl());
        match self
            .buffer
            .insert(transaction_hash, (expiry_time, Some(footprint)))
        {
            Some(prev) => {
                warn!(%transaction_hash, ?prev, "TransactionBuffer: transaction upserted");
            }
            None => {
                debug!(%transaction_hash, "TransactionBuffer: new transaction buffered");
                self.metrics.total_transactions.inc();
            }
        }
    }

    /// Update holds and in-flight reservations considering a new proposed block, which this node
    /// made or accepted as valid.
    fn register_block_proposed<REv>(
        &mut self,
        effect_builder: EffectBuilder<REv>,
        proposed_block: ProposedBlock<ClContext>,
    ) -> Effects<Event>
    where
        REv: From<StorageRequest> + Send,
    {
        let timestamp = &proposed_block.context().timestamp();
        if let Some(hold_set) = self.hold.get_mut(timestamp) {
            debug!(%timestamp, "TransactionBuffer: existing hold timestamp extended");
            hold_set.extend(
                proposed_block
                    .value()
                    .all_transactions()
                    .map(|(transaction_hash, _)| *transaction_hash),
            );
        } else {
            debug!(%timestamp, "TransactionBuffer: new hold timestamp inserted");
            self.hold.insert(
                *timestamp,
                HashSet::from_iter(
                    proposed_block
                        .value()
                        .all_transactions()
                        .map(|(transaction_hash, _)| *transaction_hash),
                ),
            );
        }
        self.metrics.held_transactions.set(
            self.hold
                .values()
                .map(|transactions| transactions.len())
                .sum::<usize>()
                .try_into()
                .unwrap_or(i64::MIN),
        );
        let transaction_hashes = proposed_block.value().all_transaction_hashes().collect();
        self.reserve_transactions(effect_builder, *timestamp, None, transaction_hashes)
    }

    /// Puts `transaction_hash` on hold for a proposed block at `timestamp`.
    ///
    /// Returns `false` if it already was held for that timestamp.
    fn hold_transaction(
        &mut self,
        timestamp: Timestamp,
        transaction_hash: TransactionHash,
    ) -> bool {
        self.hold
            .entry(timestamp)
            .or_default()
            .insert(transaction_hash)
    }

    /// Releases the holds of `transaction_hashes` for a proposed block at `timestamp`.
    fn release_held_transactions(
        &mut self,
        timestamp: Timestamp,
        transaction_hashes: &[TransactionHash],
    ) {
        if transaction_hashes.is_empty() {
            return;
        }
        if let btree_map::Entry::Occupied(mut entry) = self.hold.entry(timestamp) {
            for transaction_hash in transaction_hashes {
                let _ = entry.get_mut().remove(transaction_hash);
            }
            if entry.get().is_empty() {
                let _ = entry.remove();
            }
        }
        self.update_all_metrics();
    }

    fn register_transactions<'a>(
        &mut self,
        timestamp: Timestamp,
        transaction_hashes: impl Iterator<Item = &'a TransactionHash>,
    ) {
        let expiry_timestamp = timestamp.saturating_add(self.chainspec.transaction_config.max_ttl);

        for transaction_hash in transaction_hashes {
            if !self.buffer.contains_key(transaction_hash) {
                self.buffer
                    .insert(*transaction_hash, (expiry_timestamp, None));
            }
            self.dead.insert(*transaction_hash);
        }
        // Transactions held for proposed blocks which did not get finalized in time are eligible
        // again
        let (hold, _) = mem::take(&mut self.hold)
            .into_iter()
            .partition(|(ts, _)| *ts > timestamp);
        self.hold = hold;
        self.update_all_metrics();
    }

    /// Update buffer and holds considering a new block, which has executed.
    ///
    /// The block's transactions are dead and their holds lapse; the resources its transactions,
    /// of any kind, reserved are released, as are those of blocks finalized at or below it and of
    /// proposals it shows were abandoned. `evm_nonce_writes` move the EVM nonce cache to the state
    /// after it.
    ///
    /// If this node saw the block finalized, each of its EVM transactions must still hold its
    /// sender's account: it was locked when the block was proposed or finalized at the latest, and
    /// is only released here. One which doesn't is reported as an error.
    fn register_block(&mut self, block: &BlockV2, evm_nonce_writes: EvmNonceWrites) {
        let block_height = block.height();
        let timestamp = block.timestamp();
        debug!(%timestamp, "TransactionBuffer: register_block({}) timestamp finalized", block_height);
        for transaction_hash in self.unlocked_evm_transactions(block) {
            error!(
                %transaction_hash,
                block_height,
                "TransactionBuffer: executed block includes an EVM transaction whose sender's \
                account was not locked"
            );
        }
        let _ = self.finalized_heights.remove(&block_height);
        // Blocks finalized at or below this height which didn't execute through this node, e.g.
        // replayed after a restart, are not tracked further.
        self.finalized_heights = self
            .finalized_heights
            .split_off(&block_height.saturating_add(1));
        self.register_transactions(timestamp, block.all_transactions());
        // The cache moves to the state after the block in the same step as the block's
        // reservations are released, so a released account's nonce is never read from an older
        // state.
        self.evm_nonce_cache.apply_executed_block(
            ExecutedTip {
                height: block_height,
                state_root_hash: *block.state_root_hash(),
            },
            evm_nonce_writes.as_ref().map(|writes| {
                writes
                    .iter()
                    .map(|(account, nonce)| (AccountAddress::Evm(*account), *nonce))
            }),
        );
        for transaction_hash in block.all_transactions() {
            self.in_flight.release(transaction_hash);
        }
        self.in_flight.release_executed(block_height);
        self.in_flight.release_abandoned(timestamp);
    }

    /// Returns the EVM transactions of `block`, which has executed, that don't hold their senders'
    /// accounts although they should: if this node saw the block finalized, each of them was
    /// locked when the block was proposed or finalized at the latest, and is only released once
    /// the block has executed.
    ///
    /// Blocks this node didn't see finalized, e.g. synced from peers, are not checked.
    fn unlocked_evm_transactions(&self, block: &BlockV2) -> Vec<TransactionHash> {
        if !self.finalized_heights.contains(&block.height()) {
            return vec![];
        }
        block
            .all_transactions()
            .filter(|transaction_hash| may_reserve(transaction_hash))
            .filter(|transaction_hash| !self.in_flight.holds_account(transaction_hash))
            .copied()
            .collect()
    }

    /// When initializing the buffer, register past blocks in order to provide replay protection.
    fn register_versioned_block(&mut self, block: &Block) {
        let block_height = block.height();
        let timestamp = block.timestamp();
        debug!(
            %timestamp,
            "TransactionBuffer: register_versioned_block({}) timestamp finalized",
            block_height
        );
        match block {
            Block::V1(v1_block) => {
                let transaction_hashes: Vec<TransactionHash> = v1_block
                    .deploy_and_transfer_hashes()
                    .map(|deploy_hash| TransactionHash::Deploy(*deploy_hash))
                    .collect();
                self.register_transactions(timestamp, transaction_hashes.iter())
            }
            Block::V2(v2_block) => {
                self.register_transactions(timestamp, v2_block.all_transactions());
            }
        }
    }

    /// Update buffer and holds considering new finalized block.
    ///
    /// The resources its transactions reserve stay reserved until it has executed, and the
    /// reservations of abandoned proposals lapse.
    fn register_block_finalized<REv>(
        &mut self,
        effect_builder: EffectBuilder<REv>,
        finalized_block: &FinalizedBlock,
    ) -> Effects<Event>
    where
        REv: From<StorageRequest> + Send,
    {
        let block_height = finalized_block.height;
        let timestamp = finalized_block.timestamp;
        debug!(%timestamp, "TransactionBuffer: register_block_finalized({}) timestamp finalized", block_height);
        // After a restart the consensus protocol may replay blocks which have already executed:
        // `reserve_transactions` skips their transactions.
        let transaction_hashes = finalized_block.all_transactions().copied().collect();
        // After a restart the consensus protocol may replay blocks which have already executed.
        if self
            .evm_nonce_cache
            .tip()
            .is_none_or(|tip| tip.height < block_height)
        {
            let _ = self.finalized_heights.insert(block_height);
        }
        self.register_transactions(timestamp, finalized_block.all_transactions());
        let effects = self.reserve_transactions(
            effect_builder,
            timestamp,
            Some(block_height),
            transaction_hashes,
        );
        self.in_flight.release_abandoned(timestamp);
        effects
    }

    /// Returns eligible transactions that are buffered and not held or dead.
    fn proposable(
        &self,
        current_era_gas_price: u8,
    ) -> impl Iterator<Item = (&TransactionHash, &TransactionFootprint)> {
        debug!("TransactionBuffer: getting proposable transactions");
        self.buffer
            .iter()
            .filter(move |(th, _)| !self.hold.values().any(|hs| hs.contains(th)))
            .filter(move |(th, _)| !self.dead.contains(th))
            .filter_map(|(th, (_, maybe_footprint))| {
                maybe_footprint.as_ref().map(|footprint| (th, footprint))
            })
            .filter(move |(_, footprint)| footprint.gas_price_tolerance() >= current_era_gas_price)
    }

    /// Returns the cached nonces of the accounts of transactions proposable at `timestamp` which
    /// reserve no account another in-flight transaction has reserved.
    fn cached_evm_nonces(
        &mut self,
        current_era_gas_price: u8,
        timestamp: Timestamp,
    ) -> HashMap<AccountAddress, u64> {
        let accounts = self.proposable_evm_accounts(current_era_gas_price, timestamp);
        accounts
            .into_iter()
            .filter_map(|account| Some((account, self.evm_nonce_cache.get(&account)?)))
            .collect()
    }

    /// Returns the distinct accounts whose nonces transactions proposable at `timestamp`, which
    /// conflict with no transaction in flight, consume.
    fn proposable_evm_accounts(
        &self,
        current_era_gas_price: u8,
        timestamp: Timestamp,
    ) -> HashSet<AccountAddress> {
        self.buffer
            .iter()
            .filter_map(|(transaction_hash, (_, maybe_footprint))| {
                let footprint = maybe_footprint.as_ref()?;
                let reservation = footprint.reservation()?;
                if footprint.gas_price_tolerance() < current_era_gas_price
                    || self.dead.contains(transaction_hash)
                    || self
                        .hold
                        .values()
                        .any(|held| held.contains(transaction_hash))
                {
                    return None;
                }
                if self
                    .in_flight
                    .conflict(transaction_hash, reservation, timestamp)
                    .is_some()
                {
                    return None;
                }
                footprint.nonce_use().map(|nonce_use| nonce_use.account)
            })
            .collect()
    }

    /// Returns whether the transaction of `footprint`, which reserves resources or consumes an
    /// account nonce, can be added to a proposal at `timestamp` at its current position.
    fn evm_proposability(
        &self,
        timestamp: Timestamp,
        footprint: &TransactionFootprint,
        state_nonces: &HashMap<AccountAddress, u64>,
        nonce_chain: &NonceChain,
        reserved_accounts: &HashSet<AccountAddress>,
    ) -> EvmProposability {
        let transaction_hash = &footprint.transaction_hash();
        let reserved_account = footprint
            .reservation()
            .map(|reservation| *reservation.account());
        let nonce_use = footprint.nonce_use();
        if let Some(conflict) = footprint.reservation().and_then(|reservation| {
            self.in_flight
                .conflict(transaction_hash, reservation, timestamp)
        }) {
            debug!(
                %transaction_hash, ?conflict,
                "TransactionBuffer: EVM transaction conflicts with a transaction in flight"
            );
            return EvmProposability::NotNow;
        }
        if let Some(NonceUse { account, nonce }) = nonce_use {
            match state_nonces.get(&account) {
                Some(state_nonce) if nonce < *state_nonce => {
                    return EvmProposability::Consumed;
                }
                Some(_) => {}
                None if nonce_chain.covers(&account) => {}
                None => {
                    debug!(
                        %transaction_hash, %account,
                        "TransactionBuffer: account nonce unknown"
                    );
                    return EvmProposability::NotNow;
                }
            }
        }
        if let Some(account) =
            reserved_account.filter(|account| reserved_accounts.contains(account))
        {
            debug!(
                %transaction_hash, %account,
                "TransactionBuffer: account reserved by a transaction placed earlier in the block"
            );
            return EvmProposability::NotNow;
        }
        // The account is either covered by the chain or has a known state nonce.
        if let Some(nonce_use) = nonce_use {
            if let Err(mismatch) = nonce_chain.check(nonce_use, |account| state_nonces[account]) {
                return if mismatch.actual < mismatch.expected {
                    EvmProposability::Superseded
                } else {
                    EvmProposability::NotNow
                };
            }
        }
        EvmProposability::Proposable
    }

    fn buckets(
        &self,
        current_era_gas_price: u8,
    ) -> HashMap<ProposalBucket, Vec<(TransactionHash, &TransactionFootprint)>> {
        let proposable = self.proposable(current_era_gas_price);

        let mut buckets: HashMap<_, Vec<_>> = HashMap::new();
        for (transaction_hash, footprint) in proposable {
            let bucket = match footprint.evm_sender_nonce() {
                Some((sender, _)) => ProposalBucket::EvmSender(sender),
                None => ProposalBucket::Payload(*footprint.payload_hash()),
            };
            buckets
                .entry(bucket)
                .or_default()
                .push((*transaction_hash, footprint));
        }
        // Buckets are drained with `pop`, so EVM buckets are sorted in reverse to yield the lowest
        // nonce first. A sender may replace a transaction by sending another with the same nonce,
        // so of those the latest one is tried first. Ties are broken by hash to keep the order
        // deterministic.
        for (bucket, transactions) in buckets.iter_mut() {
            if let ProposalBucket::EvmSender(_) = bucket {
                let key = |hash: &TransactionHash, footprint: &TransactionFootprint| {
                    (
                        footprint.evm_sender_nonce().map(|(_, nonce)| nonce),
                        std::cmp::Reverse(footprint.timestamp()),
                        *hash,
                    )
                };
                transactions.sort_by(|(lhs_hash, lhs), (rhs_hash, rhs)| {
                    key(rhs_hash, rhs).cmp(&key(lhs_hash, lhs))
                });
            }
        }
        buckets
    }

    /// Returns a right-sized payload of transactions that can be proposed.
    fn appendable_block(
        &mut self,
        timestamp: Timestamp,
        era_id: EraId,
        request_expiry: Timestamp,
    ) -> AppendableBlock {
        let current_era_gas_price = match self.prices.get(&era_id) {
            Some(gas_price) => *gas_price,
            None => {
                return AppendableBlock::new(
                    self.chainspec.transaction_config.clone(),
                    self.chainspec.evm_config.clone(),
                    self.chainspec.vacancy_config.min_gas_price,
                    timestamp,
                );
            }
        };
        let mut ret = AppendableBlock::new(
            self.chainspec.transaction_config.clone(),
            self.chainspec.evm_config.clone(),
            current_era_gas_price,
            timestamp,
        );
        if Timestamp::now() >= request_expiry {
            debug!("TransactionBuffer: request expiry reached, returning empty proposal");
            return ret;
        }

        let mut holds = HashSet::new();

        let mut have_hit_mint_limit = false;
        let mut have_hit_wasm_limit = false;
        let mut have_hit_install_upgrade_limit = false;
        let mut have_hit_auction_limit = false;

        #[cfg(test)]
        let mut iter_counter = 0;
        #[cfg(test)]
        let iter_limit = self.buffer.len() * 4;

        // The nonces of the accounts of proposable EVM transactions, in the state of the highest
        // executed block. Transactions whose nonces are not cached are not proposed; the caller
        // reads missing nonces from global state beforehand.
        let state_nonces = self.cached_evm_nonces(current_era_gas_price, timestamp);
        let mut evm_nonce_chain = NonceChain::default();
        // The accounts reserved by the transactions placed in the block.
        let mut reserved_accounts: HashSet<AccountAddress> = HashSet::new();
        let mut consumed_evm_transactions = vec![];
        let mut proposed_evm_reservations = vec![];

        let mut buckets = self.buckets(current_era_gas_price);
        let mut payload_hashes_queue: VecDeque<_> = buckets.keys().cloned().collect();

        while let Some(payload_hash) = payload_hashes_queue.pop_front() {
            if Timestamp::now() > request_expiry {
                debug!("TransactionBuffer: request expiry reached, returning proposal");
                break;
            }
            #[cfg(test)]
            {
                iter_counter += 1;
                assert!(
                    iter_counter < iter_limit,
                    "the number of iterations shouldn't be too large"
                );
            }

            let Some((transaction_hash, footprint)) =
                buckets.get_mut(&payload_hash).and_then(Vec::<_>::pop)
            else {
                continue;
            };

            // bucket wasn't empty - push the hash back into the queue to be processed again on the
            // next pass
            payload_hashes_queue.push_back(payload_hash);

            // Once an EVM transaction is left out, the rest of its sender's run would execute out
            // of sequence, so the run is dropped from this proposal.
            let evm_sender_nonce = footprint.evm_sender_nonce();
            let mut end_evm_run = || {
                if let Some(bucket) = buckets.get_mut(&payload_hash) {
                    bucket.clear();
                }
            };
            if (footprint.is_mint() && have_hit_mint_limit)
                || (footprint.is_install_upgrade() && have_hit_install_upgrade_limit)
                || (footprint.is_auction() && have_hit_auction_limit)
                || (footprint.is_wasm_based() && have_hit_wasm_limit)
            {
                if evm_sender_nonce.is_some() {
                    end_evm_run();
                }
                continue;
            }
            let reservation = footprint.reservation();
            let nonce_use = footprint.nonce_use();
            if reservation.is_some() || nonce_use.is_some() {
                match self.evm_proposability(
                    timestamp,
                    footprint,
                    &state_nonces,
                    &evm_nonce_chain,
                    &reserved_accounts,
                ) {
                    EvmProposability::Proposable => {}
                    EvmProposability::Consumed => {
                        consumed_evm_transactions.push(transaction_hash);
                        continue;
                    }
                    EvmProposability::Superseded => continue,
                    EvmProposability::NotNow => {
                        end_evm_run();
                        continue;
                    }
                }
            }
            let has_multiple_approvals = footprint.approvals_count() > 1;
            match ret.add_transaction(footprint) {
                Ok(_) => {
                    debug!(%transaction_hash, "TransactionBuffer: proposing transaction");
                    holds.insert(transaction_hash);
                    if let Some(nonce_use) = nonce_use {
                        evm_nonce_chain.advance(nonce_use);
                    }
                    if let Some(reservation) = reservation {
                        let _ = reserved_accounts.insert(*reservation.account());
                        proposed_evm_reservations.push((transaction_hash, reservation));
                    }
                }
                Err(error) => {
                    if evm_sender_nonce.is_some() {
                        end_evm_run();
                    }
                    match error {
                        AddError::Duplicate => {
                            // it should be physically impossible for a duplicate transaction or
                            // transaction to be in the transaction buffer, thus this should be
                            // unreachable
                            warn!(
                                ?transaction_hash,
                                "TransactionBuffer: duplicated transaction or transfer in transaction buffer"
                            );
                        }
                        AddError::Expired => {
                            info!(
                                ?transaction_hash,
                                "TransactionBuffer: expired transaction or transfer in transaction buffer"
                            );
                        }
                        AddError::Count(lane_id) => {
                            match lane_id {
                                lane_id if lane_id == MINT_LANE_ID => {
                                    have_hit_mint_limit = true;
                                }
                                lane_id if lane_id == AUCTION_LANE_ID => {
                                    have_hit_auction_limit = true;
                                }
                                lane_id if lane_id == INSTALL_UPGRADE_LANE_ID => {
                                    have_hit_install_upgrade_limit = true;
                                }
                                _ => {
                                    have_hit_wasm_limit = true;
                                }
                            }
                            if have_hit_wasm_limit
                                && have_hit_auction_limit
                                && have_hit_install_upgrade_limit
                                && have_hit_mint_limit
                            {
                                info!(
                                    ?transaction_hash,
                                    "TransactionBuffer: block fully saturated"
                                );
                                break;
                            }
                        }
                        AddError::ApprovalCount if has_multiple_approvals => {
                            // keep iterating, we can maybe fit in a deploy with fewer approvals
                        }
                        AddError::ApprovalCount | AddError::GasLimit | AddError::BlockSize => {
                            info!(
                                ?transaction_hash,
                                %error,
                                "TransactionBuffer: a block limit has been reached"
                            );
                            // a block limit has been reached
                            break;
                        }
                        AddError::VariantMismatch(mismatch) => {
                            error!(?transaction_hash, %mismatch,
                                "TransactionBuffer: data mismatch when adding transaction"
                            );
                            // keep iterating
                        }
                        AddError::ExcessiveTtl => {
                            error!(
                                ?transaction_hash,
                                "TransactionBuffer: skipping transaction with excessive ttl"
                            );
                            // keep iterating
                        }
                        AddError::FutureDatedDeploy => {
                            error!(
                                ?transaction_hash,
                                timestamp = %footprint.timestamp(),
                                "TransactionBuffer: skipping transaction with future dated deploy"
                            );
                            // keep iterating
                        }
                    }
                }
            }
        }

        for transaction_hash in consumed_evm_transactions {
            info!(
                %transaction_hash,
                "TransactionBuffer: EVM transaction's nonce already consumed"
            );
            self.dead.insert(transaction_hash);
        }
        // This node's own proposal puts its EVM transactions in flight.
        for (transaction_hash, reservation) in proposed_evm_reservations {
            self.in_flight
                .reserve(transaction_hash, reservation, timestamp, None);
        }

        // Put a hold on all proposed transactions / transfers and update metrics
        match self.hold.entry(timestamp) {
            btree_map::Entry::Vacant(entry) => {
                entry.insert(holds);
            }
            btree_map::Entry::Occupied(mut entry) => {
                entry.get_mut().extend(holds);
            }
        }
        self.update_all_metrics();

        info!(
            "produced {}, buffer has {} held, {} dead, {} total, {} EVM transactions in flight, {} \
            cached EVM nonces",
            ret,
            self.hold
                .values()
                .map(|transactions| transactions.len())
                .sum::<usize>(),
            self.dead.len(),
            self.buffer.len(),
            self.in_flight.len(),
            self.evm_nonce_cache.len(),
        );

        ret
    }

    /// Updates all transaction count metrics based on the size of the internal structs.
    fn update_all_metrics(&mut self) {
        // if number of elements is too high to fit, we overflow the metric
        // intentionally in order to get some indication that something is wrong.
        self.metrics.held_transactions.set(
            self.hold
                .values()
                .map(|transactions| transactions.len())
                .sum::<usize>()
                .try_into()
                .unwrap_or(i64::MIN),
        );
        self.metrics
            .dead_transactions
            .set(self.dead.len().try_into().unwrap_or(i64::MIN));
        self.metrics
            .total_transactions
            .set(self.buffer.len().try_into().unwrap_or(i64::MIN));
    }
}

/// Reads the nonces of accounts from global state at an executed block.
///
/// An account without a nonce record has nonce 0. The nonce of an account which can't be read is
/// `None`.
async fn fetch_evm_nonces<REv>(
    effect_builder: EffectBuilder<REv>,
    tip: ExecutedTip,
    accounts: Vec<AccountAddress>,
) -> FetchedNonces
where
    REv: From<ContractRuntimeRequest> + Send,
{
    let queries = accounts.into_iter().map(|account| async move {
        let key = match account {
            AccountAddress::Evm(address) => Key::Evm(EvmAddr::Nonce(address)),
        };
        let request = QueryRequest::new(tip.state_root_hash, key, vec![]);
        let maybe_nonce = match effect_builder.query_global_state(request).await {
            QueryResult::Success { value, .. } => match *value {
                StoredValue::CLValue(cl_value) => cl_value.into_t::<u64>().ok(),
                _ => None,
            },
            QueryResult::ValueNotFound(_) => Some(0),
            QueryResult::RootNotFound | QueryResult::Failure(_) => None,
        };
        if maybe_nonce.is_none() {
            warn!(%account, state_root_hash = %tip.state_root_hash, "TransactionBuffer: cannot read account nonce");
        }
        (account, maybe_nonce)
    });
    futures::future::join_all(queries).await
}

/// Returns the EVM nonces written by executing a block, from its execution results, or `None` if
/// they are not all known.
pub(crate) fn evm_nonce_writes(
    block: &BlockV2,
    execution_results: &[crate::components::contract_runtime::ExecutionArtifact],
) -> EvmNonceWrites {
    use casper_types::execution::{ExecutionResult, TransformKindV2};

    if execution_results.len() != block.all_transactions().count() {
        return None;
    }
    let mut writes = BTreeMap::new();
    for artifact in execution_results {
        let effects = match &artifact.execution_result {
            ExecutionResult::V2(result) => &result.effects,
            ExecutionResult::Evm(result) => &result.effects,
            ExecutionResult::V1(_) => return None,
        };
        for transform in effects.transforms() {
            let Key::Evm(EvmAddr::Nonce(account)) = transform.key() else {
                continue;
            };
            match transform.kind() {
                TransformKindV2::Write(StoredValue::CLValue(cl_value)) => {
                    let nonce = cl_value.clone().into_t::<u64>().ok()?;
                    let _ = writes.insert(*account, nonce);
                }
                TransformKindV2::Identity => {}
                _ => return None,
            }
        }
    }
    Some(writes)
}

impl<REv> InitializedComponent<REv> for TransactionBuffer
where
    REv: From<Event>
        + From<TransactionBufferAnnouncement>
        + From<ContractRuntimeRequest>
        + From<StorageRequest>
        + Send
        + 'static,
{
    fn state(&self) -> &ComponentState {
        &self.state
    }

    fn set_state(&mut self, new_state: ComponentState) {
        info!(
            ?new_state,
            name = <Self as Component<MainEvent>>::name(self),
            "component state changed"
        );

        self.state = new_state;
    }
}

impl<REv> Component<REv> for TransactionBuffer
where
    REv: From<Event>
        + From<TransactionBufferAnnouncement>
        + From<StorageRequest>
        + From<ContractRuntimeRequest>
        + Send
        + 'static,
{
    type Event = Event;

    fn handle_event(
        &mut self,
        effect_builder: EffectBuilder<REv>,
        _rng: &mut NodeRng,
        event: Self::Event,
    ) -> Effects<Self::Event> {
        match &self.state {
            ComponentState::Fatal(msg) => {
                error!(
                    msg,
                    ?event,
                    name = <Self as Component<MainEvent>>::name(self),
                    "should not handle this event when this component has fatal error"
                );
                Effects::new()
            }
            ComponentState::Uninitialized => {
                warn!(
                    ?event,
                    name = <Self as Component<MainEvent>>::name(self),
                    "should not handle this event when component is uninitialized"
                );
                Effects::new()
            }
            ComponentState::Initializing => {
                match event {
                    Event::Initialize(blocks) => {
                        // The highest stored block is the highest executed one.
                        if let Some(highest) = blocks.iter().max_by_key(|block| block.height()) {
                            self.evm_nonce_cache.reset_tip(ExecutedTip {
                                height: highest.height(),
                                state_root_hash: *highest.state_root_hash(),
                            });
                        }
                        for block in blocks {
                            self.register_versioned_block(&block);
                        }
                        <Self as InitializedComponent<MainEvent>>::set_state(
                            self,
                            ComponentState::Initialized,
                        );
                        // start self-expiry management on initialization
                        effect_builder
                            .set_timeout(self.cfg.expiry_check_interval().into())
                            .event(move |_| Event::Expire)
                    }
                    Event::Request(_)
                    | Event::ReceiveTransactionGossiped(_)
                    | Event::StoredTransaction(_, _, _)
                    | Event::BlockProposed(_)
                    | Event::Block(..)
                    | Event::VersionedBlock(_)
                    | Event::BlockFinalized(_)
                    | Event::Expire
                    | Event::UpdateEraGasPrice { .. }
                    | Event::GetGasPriceResult(_, _, _, _, _)
                    | Event::TransactionsToReserveLoaded { .. }
                    | Event::AppendableBlockEvmNoncesFetched { .. }
                    | Event::ProposalEvmNoncesFetched { .. } => {
                        warn!(
                            ?event,
                            name = <Self as Component<MainEvent>>::name(self),
                            "should not handle this event when component is pending initialization"
                        );
                        Effects::new()
                    }
                }
            }
            ComponentState::Initialized => match event {
                Event::Initialize(_) => {
                    error!(
                        ?event,
                        name = <Self as Component<MainEvent>>::name(self),
                        "component already initialized"
                    );
                    Effects::new()
                }
                Event::Request(TransactionBufferRequest::GetAppendableBlock {
                    timestamp,
                    era_id,
                    responder,
                    request_expiry,
                }) => self.handle_get_appendable_block(
                    effect_builder,
                    timestamp,
                    era_id,
                    request_expiry,
                    responder,
                ),

                Event::GetGasPriceResult(
                    maybe_gas_price,
                    era_id,
                    timestamp,
                    request_expiry,
                    responder,
                ) => match maybe_gas_price {
                    None => responder
                        .respond(AppendableBlock::new(
                            self.chainspec.transaction_config.clone(),
                            self.chainspec.evm_config.clone(),
                            self.chainspec.vacancy_config.min_gas_price,
                            timestamp,
                        ))
                        .ignore(),
                    Some(gas_price) => {
                        self.prices.insert(era_id, gas_price);
                        self.appendable_block_with_evm_nonces(
                            effect_builder,
                            timestamp,
                            era_id,
                            request_expiry,
                            responder,
                        )
                    }
                },
                Event::Request(TransactionBufferRequest::CheckEvmNonces {
                    proposed_block,
                    proposed_block_height,
                    reservations,
                    responder,
                }) => self.check_evm_reservations(
                    effect_builder,
                    Box::new(ProposalCheck {
                        timestamp: proposed_block.context().timestamp(),
                        height: proposed_block_height,
                        reservations,
                        transaction_hashes: proposed_block
                            .value()
                            .all_transaction_hashes()
                            .collect(),
                        taken: vec![],
                        held: vec![],
                        attempt: 0,
                        responder,
                    }),
                ),
                Event::AppendableBlockEvmNoncesFetched {
                    tip,
                    nonces,
                    timestamp,
                    era_id,
                    request_expiry,
                    responder,
                } => {
                    let _ = self.evm_nonce_cache.insert_fetched(
                        tip,
                        nonces
                            .into_iter()
                            .filter_map(|(account, maybe_nonce)| Some((account, maybe_nonce?))),
                    );
                    responder
                        .respond(self.appendable_block(timestamp, era_id, request_expiry))
                        .ignore()
                }
                Event::ProposalEvmNoncesFetched { tip, nonces, check } => {
                    self.handle_proposal_evm_nonces_fetched(effect_builder, tip, nonces, check)
                }
                Event::TransactionsToReserveLoaded {
                    proposal_timestamp,
                    finalized_height,
                    reservations,
                } => {
                    self.reserve_loaded_transactions(
                        proposal_timestamp,
                        finalized_height,
                        reservations,
                    );
                    Effects::new()
                }
                Event::BlockFinalized(finalized_block) => {
                    self.register_block_finalized(effect_builder, &finalized_block)
                }
                Event::Block(block, evm_nonce_writes) => {
                    self.register_block(&block, evm_nonce_writes);
                    Effects::new()
                }
                Event::VersionedBlock(block) => {
                    self.register_versioned_block(&block);
                    Effects::new()
                }
                Event::BlockProposed(proposed) => {
                    self.register_block_proposed(effect_builder, *proposed)
                }
                Event::ReceiveTransactionGossiped(transaction_id) => {
                    Self::register_transaction_gossiped(transaction_id, effect_builder)
                }
                Event::StoredTransaction(
                    transaction_id,
                    maybe_transaction,
                    maybe_subjective_expiration_data,
                ) => {
                    match maybe_transaction {
                        Some(transaction) => {
                            self.register_transaction(
                                *transaction,
                                maybe_subjective_expiration_data,
                            );
                        }
                        None => {
                            debug!("cannot register un-stored transaction({})", transaction_id);
                        }
                    }
                    Effects::new()
                }
                Event::Expire => self.expire(effect_builder),
                Event::UpdateEraGasPrice(era_id, next_era_gas_price) => {
                    self.prices.insert(era_id, next_era_gas_price);
                    Effects::new()
                }
            },
        }
    }

    fn name(&self) -> &str {
        COMPONENT_NAME
    }
}
