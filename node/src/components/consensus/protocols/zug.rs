//! # The Zug consensus protocol.
//!
//! This protocol requires that at most _f_ out of _n > 3 f_ validators (by weight) are faulty. It
//! also assumes that there is an upper bound for the network delay: how long a message sent by a
//! correct validator can take before it is delivered.
//!
//! Under these conditions all correct nodes will reach agreement on a chain of _finalized_ blocks.
//!
//! A _quorum_ is a set of validators whose total weight is greater than _(n + f) / 2_. Thus any two
//! quorums always have a correct validator in common. Since _(n + f) / 2 < n - f_, the correct
//! validators constitute a quorum.
//!
//!
//! ## How it Works
//!
//! In every round the designated leader can sign a `Proposal` message to suggest a block. The
//! proposal also points to an earlier round in which the parent block was proposed.
//!
//! Each validator then signs an `Echo` message with the proposal's hash. Correct validators only
//! sign one `Echo` per round, so at most one proposal can get `Echo`s signed by a quorum. If there
//! is a quorum and some other conditions are met (see below), the proposal is _accepted_. The next
//! round's leader can now make a proposal that uses this one as a parent.
//!
//! Each validator that observes the proposal to be accepted in time signs a `Vote(true)` message.
//! If they time out waiting they sign `Vote(false)` instead. If a quorum signs `true`, the round is
//! _committed_ and the proposal and all its ancestors are finalized. If a quorum signs `false`, the
//! round is _skippable_: The next round's leader can now make a proposal with a parent from an
//! earlier round. Correct validators only sign either `true` or `false`, so a round can be either
//! committed or skippable but not both.
//!
//! If there is no accepted proposal all correct validators will eventually vote `false`, so the
//! round becomes skippable. This is what makes the protocol _live_: The next leader will eventually
//! be allowed to make a proposal, because either there is an accepted proposal that can be the
//! parent, or the round will eventually be skippable and an earlier round's proposal can be used as
//! a parent. If the timeout is long enough correct proposers' blocks will usually get finalized.
//!
//! For a proposal to be _accepted_, the parent proposal needs to also be accepted, and all rounds
//! between the parent and the current round must be skippable. This is what makes the protocol
//! _safe_: If two rounds are committed, their proposals must be ancestors of each other,
//! because they are not skippable. Thus no two conflicting blocks can become finalized.
//!
//! Of course there is also a first block: Whenever _all_ earlier rounds are skippable (in
//! particular in the first round) the leader may propose a block with no parent.
//!
//!
//! ## Syncing the State
//!
//! Every new signed message is optimistically sent directly to all peers. We want to guarantee that
//! it is eventually seen by all validators, even if they are not fully connected. This is
//! achieved via a pull-based randomized gossip mechanism:
//!
//! A `SyncRequest` message containing information about a random part of the local protocol state
//! is periodically sent to a random peer. The peer compares that to its local state, and responds
//! with all signed messages that it has and the other is missing.

pub(crate) mod config;
#[cfg(test)]
mod des_testing;
mod fault;
mod message;
mod params;
mod participation;
mod proposal;
mod round;
#[cfg(test)]
mod tests;

use std::{
    any::Any,
    cmp::Reverse,
    collections::{btree_map, BTreeMap, HashMap, HashSet},
    fmt::Debug,
    iter,
    path::PathBuf,
};

use datasize::DataSize;
use either::Either;
use itertools::Itertools;
use rand::{seq::IteratorRandom, Rng};
use tracing::{debug, error, event, info, trace, warn, Level};

use casper_types::{Chainspec, TimeDiff, Timestamp, U512};

use crate::{
    components::consensus::{
        config::Config,
        consensus_protocol::{
            BlockContext, ConsensusProtocol, FinalizedBlock, ProposedBlock, ProtocolOutcome,
            ProtocolOutcomes, TerminalBlockData,
        },
        era_supervisor::SerializedMessage,
        protocols,
        traits::{ConsensusValueT, Context},
        utils::{
            wal::{ReadWal, WalEntry, WriteWal},
            ValidatorIndex, ValidatorMap, Validators, Weight,
        },
        ActionId, LeaderSequence, TimerId,
    },
    types::NodeId,
    utils, NodeRng,
};
use fault::Fault;
use message::{Content, SignedMessage, SyncResponse};
use params::Params;
use participation::{Participation, ParticipationStatus};
use proposal::{HashedProposal, Proposal};
use round::Round;
use serde::{Deserialize, Serialize};

pub(crate) use message::{Message, SyncRequest};

/// The timer for syncing with a random peer.
const TIMER_ID_SYNC_PEER: TimerId = TimerId(0);
/// The timer for calling `update`.
const TIMER_ID_UPDATE: TimerId = TimerId(1);
/// The timer for logging inactive validators.
const TIMER_ID_LOG_PARTICIPATION: TimerId = TimerId(2);

/// The maximum number of future rounds we instantiate if we get messages from rounds that we
/// haven't started yet.
const MAX_FUTURE_ROUNDS: u32 = 7200; // Don't drop messages in 2-hour eras with 1-second rounds.

/// Identifies a single [`Round`] in the protocol.
pub(crate) type RoundId = u32;

type ProposalsAwaitingParent = HashSet<(RoundId, NodeId)>;
type ProposalsAwaitingValidation<C> = HashSet<(RoundId, HashedProposal<C>, NodeId)>;

/// An entry in the Write-Ahead Log, storing a message we had added to our protocol state.
#[derive(Deserialize, Serialize, Debug, PartialEq)]
#[serde(bound(
    serialize = "C::Hash: Serialize",
    deserialize = "C::Hash: Deserialize<'de>",
))]
pub(crate) enum ZugWalEntry<C: Context> {
    /// A signed echo or vote.
    SignedMessage(SignedMessage<C>),
    /// A proposal.
    Proposal(Proposal<C>, RoundId),
    /// Evidence of a validator double-signing.
    Evidence(SignedMessage<C>, Content<C>, C::Signature),
}

impl<C: Context> WalEntry for ZugWalEntry<C> {}

/// Contains the portion of the state required for an active validator to participate in the
/// protocol.
#[derive(DataSize)]
pub(crate) struct ActiveValidator<C>
where
    C: Context,
{
    idx: ValidatorIndex,
    secret: C::ValidatorSecret,
}

impl<C: Context> Debug for ActiveValidator<C> {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("ActiveValidator")
            .field("idx", &self.idx)
            .field("secret", &"<REDACTED>")
            .finish()
    }
}

struct FaultySender(NodeId);

/// Contains the state required for the protocol.
#[derive(Debug, DataSize)]
pub(crate) struct Zug<C>
where
    C: Context,
{
    /// Contains numerical parameters for the protocol
    params: Params<C>,
    /// The timeout for the current round's proposal, in milliseconds
    proposal_timeout_millis: f64,
    /// The validators in this instantiation of the protocol
    validators: Validators<C::ValidatorId>,
    /// If we are a validator ourselves, we must know which index we
    /// are in the [`Validators`] and have a private key for consensus.
    active_validator: Option<ActiveValidator<C>>,
    /// When an era has already completed, sometimes we still need to keep
    /// it around to provide evidence for equivocation in previous eras.
    evidence_only: bool,
    /// Proposals which have not yet had their parent accepted, by parent round ID.
    proposals_waiting_for_parent:
        HashMap<RoundId, HashMap<HashedProposal<C>, ProposalsAwaitingParent>>,
    /// Incoming blocks we can't add yet because we are waiting for validation.
    proposals_waiting_for_validation: HashMap<ProposedBlock<C>, ProposalsAwaitingValidation<C>>,
    /// If we requested a new block from the block proposer component this contains the proposal's
    /// round ID and the parent's round ID, if there is a parent.
    pending_proposal: Option<(BlockContext<C>, RoundId, Option<RoundId>)>,
    leader_sequence: LeaderSequence,
    /// The [`Round`]s of this protocol which we've instantiated.
    rounds: BTreeMap<RoundId, Round<C>>,
    /// List of faulty validators and their type of fault.
    faults: HashMap<ValidatorIndex, Fault<C>>,
    /// The configuration for the protocol
    config: config::Config,
    /// This is a signed message for every validator we have received a signature from.
    active: ValidatorMap<Option<SignedMessage<C>>>,
    /// The lowest round ID of a block that could still be finalized in the future.
    first_non_finalized_round_id: RoundId,
    /// The lowest round that needs to be considered in `upgrade`.
    maybe_dirty_round_id: Option<RoundId>,
    /// The lowest non-skippable round without an accepted value.
    current_round: RoundId,
    /// The time when the current round started.
    current_round_start: Timestamp,
    /// Whether anything was recently added to the protocol state.
    progress_detected: bool,
    /// Whether or not the protocol is currently paused
    paused: bool,
    /// The next update we have set a timer for. This helps deduplicate redundant calls to
    /// `update`.
    next_scheduled_update: Timestamp,
    /// The write-ahead log to prevent honest nodes from double-signing upon restart.
    write_wal: Option<WriteWal<ZugWalEntry<C>>>,
    /// A map of random IDs -> tipmestamp of when it has been created, allowing to
    /// verify that a response has been asked for.
    sent_sync_requests: registered_sync::RegisteredSync,
}

impl<C: Context + 'static> Zug<C> {
    fn new_with_params(
        validators: Validators<C::ValidatorId>,
        params: Params<C>,
        config: &config::Config,
        prev_cp: Option<&dyn ConsensusProtocol<C>>,
        seed: u64,
    ) -> Zug<C> {
        let weights = protocols::common::validator_weights::<C>(&validators);
        let active: ValidatorMap<_> = weights.iter().map(|_| None).collect();

        // Use the estimate from the previous era as the proposal timeout. Start with one minimum
        // timeout times the grace period factor: This is what we would settle on if proposals
        // always got accepted exactly after one minimum timeout.
        let proposal_timeout_millis = prev_cp
            .and_then(|cp| cp.as_any().downcast_ref::<Zug<C>>())
            .map(|zug| zug.proposal_timeout_millis)
            .unwrap_or_else(|| {
                config.proposal_timeout.millis() as f64
                    * (config.proposal_grace_period as f64 / 100.0 + 1.0)
            });

        let mut can_propose: ValidatorMap<bool> = weights.iter().map(|_| true).collect();
        for vidx in validators.iter_cannot_propose_idx() {
            can_propose[vidx] = false;
        }
        let faults: HashMap<_, _> = validators
            .iter_banned_idx()
            .map(|idx| (idx, Fault::Banned))
            .collect();

        let leader_sequence = LeaderSequence::new(seed, &weights, can_propose);

        info!(
            instance_id = %params.instance_id(),
            era_start_time = %params.start_timestamp(),
            %proposal_timeout_millis,
            "initializing Zug instance",
        );

        Zug {
            leader_sequence,
            proposals_waiting_for_parent: HashMap::new(),
            proposals_waiting_for_validation: HashMap::new(),
            rounds: BTreeMap::new(),
            first_non_finalized_round_id: 0,
            maybe_dirty_round_id: None,
            current_round: 0,
            current_round_start: Timestamp::MAX,
            evidence_only: false,
            faults,
            active,
            config: config.clone(),
            params,
            proposal_timeout_millis,
            validators,
            active_validator: None,
            pending_proposal: None,
            progress_detected: false,
            paused: false,
            next_scheduled_update: Timestamp::MAX,
            write_wal: None,
            sent_sync_requests: Default::default(),
        }
    }

    /// Creates a new [`Zug`] instance.
    #[allow(clippy::too_many_arguments)]
    fn new(
        instance_id: C::InstanceId,
        validator_stakes: BTreeMap<C::ValidatorId, U512>,
        faulty: &HashSet<C::ValidatorId>,
        inactive: &HashSet<C::ValidatorId>,
        chainspec: &Chainspec,
        config: &Config,
        prev_cp: Option<&dyn ConsensusProtocol<C>>,
        era_start_time: Timestamp,
        seed: u64,
    ) -> Zug<C> {
        let validators = protocols::common::validators::<C>(faulty, inactive, validator_stakes);
        let core_config = &chainspec.core_config;

        let params = Params::new(
            instance_id,
            core_config.minimum_block_time,
            era_start_time,
            core_config.minimum_era_height,
            era_start_time.saturating_add(core_config.era_duration),
            protocols::common::ftt::<C>(core_config.finality_threshold_fraction, &validators),
        );

        Zug::new_with_params(validators, params, &config.zug, prev_cp, seed)
    }

    /// Creates a new boxed [`Zug`] instance.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn new_boxed(
        instance_id: C::InstanceId,
        validator_stakes: BTreeMap<C::ValidatorId, U512>,
        faulty: &HashSet<C::ValidatorId>,
        inactive: &HashSet<C::ValidatorId>,
        chainspec: &Chainspec,
        config: &Config,
        prev_cp: Option<&dyn ConsensusProtocol<C>>,
        era_start_time: Timestamp,
        seed: u64,
        now: Timestamp,
        wal_file: PathBuf,
    ) -> (Box<dyn ConsensusProtocol<C>>, ProtocolOutcomes<C>) {
        let mut zug = Self::new(
            instance_id,
            validator_stakes,
            faulty,
            inactive,
            chainspec,
            config,
            prev_cp,
            era_start_time,
            seed,
        );

        let outcomes = zug.open_wal(wal_file, now);

        (Box::new(zug), outcomes)
    }

    /// Returns our validator index (if we are an active validator).
    fn our_idx(&self) -> Option<u32> {
        self.active_validator.as_ref().map(|av| av.idx.0)
    }

    /// Prints a log statement listing the inactive and faulty validators.
    fn log_participation(&self) {
        let mut inactive_w: u64 = 0;
        let mut faulty_w: u64 = 0;
        let total_w = self.validators.total_weight().0;
        let mut inactive_validators = Vec::new();
        let mut faulty_validators = Vec::new();
        for (idx, v_id) in self.validators.enumerate_ids() {
            if let Some(status) = ParticipationStatus::for_index(idx, self) {
                match status {
                    ParticipationStatus::Equivocated
                    | ParticipationStatus::EquivocatedInOtherEra => {
                        faulty_w = faulty_w.saturating_add(self.validators.weight(idx).0);
                        faulty_validators.push((idx, v_id.clone(), status));
                    }
                    ParticipationStatus::Inactive | ParticipationStatus::LastSeenInRound(_) => {
                        inactive_w = inactive_w.saturating_add(self.validators.weight(idx).0);
                        inactive_validators.push((idx, v_id.clone(), status));
                    }
                }
            }
        }
        inactive_validators.sort_by_key(|(idx, _, status)| (Reverse(*status), *idx));
        faulty_validators.sort_by_key(|(idx, _, status)| (Reverse(*status), *idx));
        let inactive_w_100 = u128::from(inactive_w).saturating_mul(100);
        let faulty_w_100 = u128::from(faulty_w).saturating_mul(100);
        let participation = Participation::<C> {
            instance_id: *self.instance_id(),
            inactive_stake_percent: utils::div_round(inactive_w_100, u128::from(total_w)) as u8,
            faulty_stake_percent: utils::div_round(faulty_w_100, u128::from(total_w)) as u8,
            inactive_validators,
            faulty_validators,
        };
        info!(
            our_idx = self.our_idx(),
            ?participation,
            "validator participation"
        );
    }

    /// Returns whether the switch block has already been finalized.
    fn finalized_switch_block(&self) -> bool {
        if let Some(round_id) = self.first_non_finalized_round_id.checked_sub(1) {
            self.accepted_switch_block(round_id) || self.accepted_spin_proposal(round_id)
        } else {
            false
        }
    }

    /// Returns whether a block was accepted that, if finalized, would be the last one.
    fn accepted_switch_block(&self, round_id: RoundId) -> bool {
        match self.round(round_id).and_then(Round::accepted_proposal) {
            None => false,
            Some((height, proposal)) => self.is_switch_block(height, proposal),
        }
    }

    /// Returns whether `proposal`, at the given height relative to the era start, is the switch
    /// block.
    fn is_switch_block(&self, height: u64, proposal: &HashedProposal<C>) -> bool {
        proposal.maybe_block().is_some() // not a spin proposal
            && height.saturating_add(1) >= self.params.end_height() // reached era height
            && proposal.timestamp() >= self.params.end_timestamp() // minimum era duration
    }

    /// Returns whether a proposal with the given parent (and the parent's relative height) is
    /// allowed to be a spin proposal if `is_spin`, or to carry a block otherwise.
    ///
    /// A proposal must be a spin proposal if and only if its parent is the switch block or another
    /// spin proposal: no block can follow the switch block, and an accepted spin proposal is taken
    /// as proof that the switch block was finalized (see `finalized_switch_block`). A proposal
    /// without a parent is the era's first block, so it cannot be a spin proposal.
    fn spin_matches_parent(
        &self,
        maybe_parent: Option<(u64, &HashedProposal<C>)>,
        is_spin: bool,
    ) -> bool {
        let parent_is_terminal = maybe_parent.is_some_and(|(height, parent)| {
            parent.maybe_block().is_none() || self.is_switch_block(height, parent)
        });
        parent_is_terminal == is_spin
    }

    /// Returns whether a proposal without a block was accepted, i.e. whether some ancestor of the
    /// accepted proposal is a switch block.
    fn accepted_spin_proposal(&self, round_id: RoundId) -> bool {
        match self.round(round_id).and_then(Round::accepted_proposal) {
            None => false,
            Some((_, proposal)) => proposal.maybe_block().is_none(),
        }
    }

    /// Returns whether the validator has already sent an `Echo` in this round.
    fn has_echoed(&self, round_id: RoundId, validator_idx: ValidatorIndex) -> bool {
        self.round(round_id)
            .is_some_and(|round| round.has_echoed(validator_idx))
    }

    /// Returns whether the validator has already cast a `true` or `false` vote.
    fn has_voted(&self, round_id: RoundId, validator_idx: ValidatorIndex) -> bool {
        self.round(round_id)
            .is_some_and(|round| round.has_voted(validator_idx))
    }

    /// Request the latest state from a random peer.
    fn handle_sync_peer_timer(&mut self, now: Timestamp, rng: &mut NodeRng) -> ProtocolOutcomes<C> {
        if self.evidence_only || self.finalized_switch_block() {
            return vec![]; // Era has ended. No further progress is expected.
        }
        trace!(
            our_idx = self.our_idx(),
            instance_id = ?self.instance_id(),
            "syncing with random peer",
        );
        // Inform a peer about our protocol state and schedule the next request.
        let first_validator_idx = ValidatorIndex(rng.gen_range(0..self.validators.len() as u32));
        let round_id = (self.first_non_finalized_round_id..=self.current_round)
            .choose(rng)
            .unwrap_or(self.current_round);
        let payload = self.create_sync_request(rng, first_validator_idx, round_id);
        let mut outcomes = vec![ProtocolOutcome::CreatedRequestToRandomValidator(
            SerializedMessage::from_message(&payload),
        )];
        // Periodically sync the state with a random peer.
        if let Some(interval) = self.config.sync_state_interval {
            outcomes.push(ProtocolOutcome::ScheduleTimer(
                now.saturating_add(interval),
                TIMER_ID_SYNC_PEER,
            ));
        }
        outcomes
    }

    /// Prints a log message if the message is a proposal.
    fn log_proposal(&self, proposal: &HashedProposal<C>, round_id: RoundId, msg: &str) {
        let creator_index = self.leader(round_id);
        let creator = if let Some(creator) = self.validators.id(creator_index) {
            creator
        } else {
            error!(
                our_idx = self.our_idx(),
                ?creator_index,
                ?round_id,
                "{}: invalid creator",
                msg
            );
            return;
        };
        info!(
            our_idx = self.our_idx(),
            hash = %proposal.hash(),
            %creator,
            creator_index = creator_index.0,
            round_id,
            timestamp = %proposal.timestamp(),
            "{}", msg,
        );
    }

    /// Creates a `SyncRequest` message to inform a peer about our view of the given round, so that
    /// the peer can send us any data we are missing.
    ///
    /// If there are more than 128 validators, the information only covers echoes and votes of
    /// validators with index in `first_validator_idx..=(first_validator_idx + 127)`.
    fn create_sync_request(
        &mut self,
        rng: &mut NodeRng,
        first_validator_idx: ValidatorIndex,
        round_id: RoundId,
    ) -> SyncRequest<C> {
        let faulty = self.validator_bit_field(first_validator_idx, self.faults.keys().cloned());
        let active = self.validator_bit_field(first_validator_idx, self.active.keys_some());
        let round = match self.round(round_id) {
            Some(round) => round,
            None => {
                return SyncRequest::new_empty_round(
                    round_id,
                    first_validator_idx,
                    faulty,
                    active,
                    *self.instance_id(),
                    self.sent_sync_requests.create_and_register_new_id(rng),
                );
            }
        };
        let true_votes =
            self.validator_bit_field(first_validator_idx, round.votes(true).keys_some());
        let false_votes =
            self.validator_bit_field(first_validator_idx, round.votes(false).keys_some());
        // We only request information about the proposal with the most echoes, by weight.
        // TODO: If there's no quorum, should we prefer the one for which we have the leader's echo?
        let proposal_hash = round.quorum_echoes().or_else(|| {
            round
                .echoes()
                .iter()
                .max_by_key(|(_, echo_map)| self.sum_weights(echo_map.keys()))
                .map(|(hash, _)| *hash)
        });
        let has_proposal = round.proposal().map(HashedProposal::hash) == proposal_hash.as_ref();
        let mut echoes = 0;
        if let Some(echo_map) = proposal_hash.and_then(|hash| round.echoes().get(&hash)) {
            echoes = self.validator_bit_field(first_validator_idx, echo_map.keys().cloned());
        }

        // We create a new ID that the responder will use to show it's allowed to do so:
        let sync_id = self.sent_sync_requests.create_and_register_new_id(rng);

        SyncRequest {
            round_id,
            proposal_hash,
            has_proposal,
            first_validator_idx,
            echoes,
            true_votes,
            false_votes,
            active,
            faulty,
            instance_id: *self.instance_id(),
            sync_id,
        }
    }

    /// Returns a bit field where each bit stands for a validator: the least significant one for
    /// `first_idx` and the most significant one for `fist_idx + 127`, wrapping around at the total
    /// number of validators. The bits of the validators in `index_iter` that fall into that
    /// range are set to `1`, the others are `0`.
    fn validator_bit_field(
        &self,
        ValidatorIndex(first_idx): ValidatorIndex,
        index_iter: impl Iterator<Item = ValidatorIndex>,
    ) -> u128 {
        let validator_count = self.validators.len() as u32;
        if first_idx >= validator_count {
            return 0;
        }
        let mut bit_field: u128 = 0;
        for ValidatorIndex(v_idx) in index_iter {
            // The validator's bit is v_idx - first_idx, but we wrap around.
            let idx = match v_idx.overflowing_sub(first_idx) {
                (idx, false) => idx,
                // An underflow occurred. Add validator_count to wrap back around.
                (idx, true) => idx.wrapping_add(validator_count),
            };
            if idx < u128::BITS {
                bit_field |= 1_u128.wrapping_shl(idx); // Set bit number i to 1.
            }
        }
        bit_field
    }

    /// Returns an iterator over all validator indexes whose bits in the `bit_field` are `1`, where
    /// the least significant one stands for `first_idx` and the most significant one for
    /// `first_idx + 127`, wrapping around.
    fn iter_validator_bit_field(
        &self,
        ValidatorIndex(mut idx): ValidatorIndex,
        mut bit_field: u128,
    ) -> impl Iterator<Item = ValidatorIndex> {
        let validator_count = self.validators.len() as u32;
        iter::from_fn(move || {
            if bit_field == 0 || idx >= validator_count {
                return None; // No remaining bits with value 1.
            }
            let zeros = bit_field.trailing_zeros();
            // The index of the validator whose bit is 1. We shift the bits to the right so that the
            // least significant bit now corresponds to this one, then we output the index and set
            // the bit to 0.
            bit_field = bit_field.wrapping_shr(zeros);
            bit_field &= !1;
            idx = match idx.overflowing_add(zeros) {
                (i, false) => i,
                // If an overflow occurs, go back via an underflow, so the value modulo
                // validator_count is correct again.
                (i, true) => i
                    .checked_rem(validator_count)?
                    .wrapping_sub(validator_count),
            }
            .checked_rem(validator_count)?;
            Some(ValidatorIndex(idx))
        })
    }

    /// Returns whether `v_idx` is covered by a validator index that starts at `first_idx`.
    fn validator_bit_field_includes(
        &self,
        ValidatorIndex(first_idx): ValidatorIndex,
        ValidatorIndex(v_idx): ValidatorIndex,
    ) -> bool {
        let validator_count = self.validators.len() as u32;
        if first_idx >= validator_count {
            return false;
        }
        let high_bit = u128::BITS.saturating_sub(1);
        // The overflow bit is the 33rd bit of the actual sum.
        let (last_idx, last_idx_overflow) = first_idx.overflowing_add(high_bit);
        if v_idx >= first_idx {
            // v_idx is at least first_idx, so it's in the range unless it's higher than the last
            // index, taking into account its 33rd bit.
            last_idx_overflow || v_idx <= last_idx
        } else {
            // v_idx is less than first_idx. But if going from the first to the last index we wrap
            // around, we might still arrive at v_idx:
            let (v_idx2, v_idx2_overflow) = v_idx.overflowing_add(validator_count);
            if v_idx2_overflow == last_idx_overflow {
                v_idx2 <= last_idx
            } else {
                last_idx_overflow
            }
        }
    }

    /// Returns the leader in the specified round.
    pub(crate) fn leader(&self, round_id: RoundId) -> ValidatorIndex {
        if let Some(round) = self.round(round_id) {
            return round.leader();
        }
        self.leader_sequence.leader(u64::from(round_id))
    }

    fn create_message(
        &mut self,
        round_id: RoundId,
        content: Content<C>,
    ) -> Option<SignedMessage<C>> {
        let (validator_idx, secret_key) = if let Some(active_validator) = &self.active_validator {
            (active_validator.idx, &active_validator.secret)
        } else {
            return None;
        };
        if self.paused {
            return None;
        }
        let already_signed = match &content {
            Content::Echo(_) => self.has_echoed(round_id, validator_idx),
            Content::Vote(_) => self.has_voted(round_id, validator_idx),
        };
        if already_signed {
            return None;
        }
        let signed_msg = SignedMessage::sign_new(
            round_id,
            *self.instance_id(),
            content,
            validator_idx,
            secret_key,
        );
        // We only return the new message if we are able to record it. If that fails we
        // wouldn't know about our own message after a restart and risk double-signing.
        if self.record_entry(&ZugWalEntry::SignedMessage(signed_msg.clone()))
            && self.add_content(signed_msg.clone())
        {
            Some(signed_msg)
        } else {
            debug!(
                our_idx = self.our_idx(),
                %round_id,
                ?content,
                "couldn't record a signed message in the WAL or add it to the protocol state"
            );
            None
        }
    }

    /// If we are an active validator and it would be safe for us to sign this message and we
    /// haven't signed it before, we sign it, add it to our state and gossip it to the network.
    ///
    /// Does not call `update`!
    fn create_and_gossip_message(
        &mut self,
        round_id: RoundId,
        content: Content<C>,
    ) -> ProtocolOutcomes<C> {
        let maybe_signed_msg = self.create_message(round_id, content);
        maybe_signed_msg
            .into_iter()
            .map(|signed_msg| {
                let message = Message::Signed(signed_msg);
                ProtocolOutcome::CreatedGossipMessage(SerializedMessage::from_message(&message))
            })
            .collect()
    }

    /// When we receive evidence for a fault, we must notify the rest of the network of this
    /// evidence. Beyond that, we can remove all of the faulty validator's previous information
    /// from the protocol state.
    fn handle_fault(
        &mut self,
        signed_msg: SignedMessage<C>,
        validator_id: C::ValidatorId,
        content2: Content<C>,
        signature2: C::Signature,
        now: Timestamp,
    ) -> ProtocolOutcomes<C> {
        self.record_entry(&ZugWalEntry::Evidence(
            signed_msg.clone(),
            content2,
            signature2,
        ));
        self.handle_fault_no_wal(signed_msg, validator_id, content2, signature2, now)
    }

    /// Internal to handle_fault, documentation from that applies
    fn handle_fault_no_wal(
        &mut self,
        signed_msg: SignedMessage<C>,
        validator_id: C::ValidatorId,
        content2: Content<C>,
        signature2: C::Signature,
        now: Timestamp,
    ) -> ProtocolOutcomes<C> {
        let validator_idx = signed_msg.validator_idx;
        warn!(
            our_idx = self.our_idx(),
            ?signed_msg,
            ?content2,
            id = %validator_id,
            "validator double-signed"
        );
        let fault = Fault::Direct(signed_msg, content2, signature2);
        self.faults.insert(validator_idx, fault);
        if Some(validator_idx) == self.active_validator.as_ref().map(|av| av.idx) {
            error!(our_idx = validator_idx.0, "we are faulty; deactivating");
            self.active_validator = None;
        }
        self.active[validator_idx] = None;
        self.progress_detected = true;
        let mut outcomes = vec![ProtocolOutcome::NewEvidence(validator_id)];
        if self.faulty_weight() > self.params.ftt() {
            outcomes.push(ProtocolOutcome::FttExceeded);
            return outcomes;
        }

        // Remove all votes and echoes from the faulty validator: They count towards every quorum
        // now so nobody has to store their messages.
        for round in self.rounds.values_mut() {
            round.remove_votes_and_echoes(validator_idx);
        }

        // Recompute quorums; if any new quorums are found, call `update`.
        for round_id in
            self.first_non_finalized_round_id..=self.rounds.keys().last().copied().unwrap_or(0)
        {
            if !self.rounds.contains_key(&round_id) {
                continue;
            }
            if self.rounds[&round_id].quorum_echoes().is_none() {
                let hashes = self.rounds[&round_id]
                    .echoes()
                    .keys()
                    .copied()
                    .collect_vec();
                if hashes
                    .into_iter()
                    .any(|hash| self.check_new_echo_quorum(round_id, hash))
                {
                    self.mark_dirty(round_id);
                }
            }
            if self.check_new_vote_quorum(round_id, true)
                || self.check_new_vote_quorum(round_id, false)
            {
                self.mark_dirty(round_id);
            }
        }
        debug!(round_id = ?self.current_round, "Calling update after handle_fault_no_wal");
        outcomes.extend(self.update(now));
        outcomes
    }

    /// When we receive a request to synchronize, we must take a careful diff of our state and the
    /// state in the sync state to ensure we send them exactly what they need to get back up to
    /// speed in the network.
    fn handle_sync_request(
        &self,
        sync_request: SyncRequest<C>,
        sender: NodeId,
    ) -> (ProtocolOutcomes<C>, Option<SerializedMessage>) {
        let SyncRequest {
            round_id,
            mut proposal_hash,
            mut has_proposal,
            first_validator_idx,
            mut echoes,
            true_votes,
            false_votes,
            active,
            faulty,
            instance_id,
            sync_id,
        } = sync_request;
        if first_validator_idx.0 >= self.validators.len() as u32 {
            info!(
                our_idx = self.our_idx(),
                first_validator_idx = first_validator_idx.0,
                %sender,
                "invalid SyncRequest message"
            );
            return (vec![ProtocolOutcome::Disconnect(sender)], None);
        }

        // If we don't have that round we have no information the requester is missing.
        let round = match self.round(round_id) {
            Some(round) => round,
            None => return (vec![], None),
        };

        // If the peer has no or a wrong proposal we assume they don't have any echoes for the
        // correct one. We don't send them the right proposal, though: they might already have it.
        if round.quorum_echoes() != proposal_hash && round.quorum_echoes().is_some() {
            has_proposal = true;
            echoes = 0;
            proposal_hash = round.quorum_echoes();
        }

        // The bit field of validators we know to be faulty.
        let our_faulty = self.validator_bit_field(first_validator_idx, self.faults.keys().cloned());
        // The echo signatures and proposal/hash we will send in the response.
        let mut proposal_or_hash = None;
        let mut echo_sigs = BTreeMap::new();
        // The bit field of validators we have echoes from in this round.
        let mut our_echoes: u128 = 0;

        if let Some(hash) = proposal_hash {
            if let Some(echo_map) = round.echoes().get(&hash) {
                // Send them echoes they are missing, but exclude faulty validators.
                our_echoes =
                    self.validator_bit_field(first_validator_idx, echo_map.keys().cloned());
                let missing_echoes = our_echoes & !(echoes | faulty | our_faulty);
                for v_idx in self.iter_validator_bit_field(first_validator_idx, missing_echoes) {
                    echo_sigs.insert(v_idx, echo_map[&v_idx]);
                }
                if has_proposal {
                    proposal_or_hash = Some(Either::Right(hash));
                } else {
                    // If they don't have the proposal make sure we include the leader's echo.
                    let leader_idx = round.leader();
                    if !self.validator_bit_field_includes(first_validator_idx, leader_idx) {
                        if let Some(signature) = echo_map.get(&leader_idx) {
                            echo_sigs.insert(leader_idx, *signature);
                        }
                    }
                    if let Some(proposal) = round.proposal() {
                        if *proposal.hash() == hash {
                            proposal_or_hash = Some(Either::Left(proposal.inner().clone()));
                        }
                    }
                }
            }
        }

        // Send them votes they are missing, but exclude faulty validators. If there already is a
        // quorum omit the votes that go against the quorum, since they are irrelevant.
        let our_true_votes: u128 = if round.quorum_votes() == Some(false) {
            0
        } else {
            self.validator_bit_field(first_validator_idx, round.votes(true).keys_some())
        };
        let missing_true_votes = our_true_votes & !(true_votes | faulty | our_faulty);
        let true_vote_sigs = self
            .iter_validator_bit_field(first_validator_idx, missing_true_votes)
            .map(|v_idx| (v_idx, round.votes(true)[v_idx].unwrap()))
            .collect();
        let our_false_votes: u128 = if round.quorum_votes() == Some(true) {
            0
        } else {
            self.validator_bit_field(first_validator_idx, round.votes(false).keys_some())
        };
        let missing_false_votes = our_false_votes & !(false_votes | faulty | our_faulty);
        let false_vote_sigs = self
            .iter_validator_bit_field(first_validator_idx, missing_false_votes)
            .map(|v_idx| (v_idx, round.votes(false)[v_idx].unwrap()))
            .collect();

        let mut outcomes = vec![];

        // Add evidence for validators they don't know are faulty.
        let missing_faulty = our_faulty & !faulty;
        let mut evidence = vec![];
        for v_idx in self.iter_validator_bit_field(first_validator_idx, missing_faulty) {
            match &self.faults[&v_idx] {
                Fault::Banned => {
                    info!(
                        our_idx = self.our_idx(),
                        validator_index = v_idx.0,
                        %sender,
                        "peer disagrees about banned validator; disconnecting"
                    );
                    return (vec![ProtocolOutcome::Disconnect(sender)], None);
                }
                Fault::Direct(signed_msg, content2, signature2) => {
                    evidence.push((signed_msg.clone(), *content2, *signature2));
                }
                Fault::Indirect => {
                    let vid = self.validators.id(v_idx).unwrap().clone();
                    outcomes.push(ProtocolOutcome::SendEvidence(sender, vid));
                }
            }
        }

        // Send any signed messages that prove a validator is not completely inactive. We only
        // need to do this for validators that the requester doesn't know are active, and that
        // we haven't already included any signature from in our votes, echoes or evidence.
        let our_active = self.validator_bit_field(first_validator_idx, self.active.keys_some());
        let missing_active =
            our_active & !(active | our_echoes | our_true_votes | our_false_votes | our_faulty);
        let signed_messages = self
            .iter_validator_bit_field(first_validator_idx, missing_active)
            .filter_map(|v_idx| self.active[v_idx].clone())
            .collect();

        // Send the serialized sync response to the requester
        let sync_response = SyncResponse {
            round_id,
            proposal_or_hash,
            echo_sigs,
            true_vote_sigs,
            false_vote_sigs,
            signed_messages,
            evidence,
            instance_id,
            sync_id,
        };
        (
            outcomes,
            Some(SerializedMessage::from_message(&Message::SyncResponse(
                sync_response,
            ))),
        )
    }

    /// The response containing the parts from the sender's protocol state that we were missing.
    fn handle_sync_response(
        &mut self,
        sync_response: SyncResponse<C>,
        sender: NodeId,
        now: Timestamp,
    ) -> ProtocolOutcomes<C> {
        let SyncResponse {
            round_id,
            proposal_or_hash,
            echo_sigs,
            true_vote_sigs,
            false_vote_sigs,
            signed_messages,
            evidence,
            instance_id,
            sync_id,
        } = sync_response;

        // We have not asked for any sync response:
        if self.sent_sync_requests.try_remove_id(sync_id).is_none() {
            debug!(
                ?round_id,
                ?sync_id,
                "Disconnecting from peer due to unwanted sync response"
            );
            return vec![ProtocolOutcome::Disconnect(sender)];
        }

        // `echo_sigs`, `true_vote_sigs` and `false_vote_sigs` ought not to have more items than the
        // amount of validators. In such a case, the sender is malicious.
        if echo_sigs
            .len()
            .max(true_vote_sigs.len())
            .max(false_vote_sigs.len())
            > self.validators.len()
        {
            debug!(
                ?round_id,
                ?sync_id,
                "Disconnecting from peer due to mismatching echos number"
            );
            return vec![ProtocolOutcome::Disconnect(sender)];
        }

        let local_round_id = self.current_round;
        let (proposal_hash, proposal) = match proposal_or_hash {
            Some(Either::Left(proposal)) => {
                let hashed_prop = HashedProposal::new(proposal);
                let hash = hashed_prop.hash();
                debug!(?hash, ?round_id, ?local_round_id, "Got proposal from peer");
                (Some(*hash), Some(hashed_prop))
            }
            Some(Either::Right(hash)) => {
                debug!(
                    ?hash,
                    ?round_id,
                    ?local_round_id,
                    "Got proposal hash from peer"
                );
                (Some(hash), None)
            }
            None => {
                debug!(
                    ?round_id,
                    ?local_round_id,
                    "Got no proposal or hash from peer"
                );
                (None, None)
            }
        };

        // `signed_messages` is now the previous `signed_messages` + all the messages from
        // `echo_sigs`, `true_vote_sigs` and `false_vote_sigs`:
        let signed_messages = {
            let echo_sigs = proposal_hash
                .map(move |hash| {
                    echo_sigs
                        .into_iter()
                        .map(move |(validator_idx, signature)| {
                            (validator_idx, Content::Echo(hash), signature)
                        })
                })
                .into_iter()
                .flatten();
            let true_vote_sigs = true_vote_sigs
                .into_iter()
                .map(|(validator_idx, signature)| (validator_idx, Content::Vote(true), signature));
            let false_vote_sigs = false_vote_sigs
                .into_iter()
                .map(|(validator_idx, signature)| (validator_idx, Content::Vote(false), signature));

            let sigs = echo_sigs.chain(true_vote_sigs).chain(false_vote_sigs).map(
                |(validator_idx, content, signature)| SignedMessage {
                    round_id,
                    instance_id,
                    content,
                    validator_idx,
                    signature,
                },
            );

            signed_messages.into_iter().chain(sigs)
        };

        let handle_outcomes = move || -> Result<_, FaultySender> {
            let mut outcomes = vec![];
            for signed_msg in signed_messages {
                outcomes.extend(self.handle_signed_message(signed_msg, sender, now)?);
            }
            for (signed_msg, content2, signature2) in evidence {
                outcomes
                    .extend(self.handle_evidence(signed_msg, content2, signature2, sender, now)?);
            }
            if let Some(proposal) = proposal {
                outcomes.extend(self.handle_proposal(round_id, proposal, sender, now)?);
            }
            Ok(outcomes)
        };

        outcomes_or_disconnect(handle_outcomes())
    }

    /// The main entry point for signed echoes or votes. This function mostly authenticates
    /// and authorizes the message, passing it to [`add_content`] if it passes snuff for the
    /// main protocol logic.
    fn handle_signed_message(
        &mut self,
        signed_msg: SignedMessage<C>,
        sender: NodeId,
        now: Timestamp,
    ) -> Result<ProtocolOutcomes<C>, FaultySender> {
        let our_idx = self.our_idx();
        let validator_idx = signed_msg.validator_idx;
        let validator_id = if let Some(validator_id) = self.validators.id(validator_idx) {
            validator_id.clone()
        } else {
            warn!(
                our_idx,
                ?signed_msg,
                %sender,
                "invalid incoming message: validator index out of range",
            );
            return Err(FaultySender(sender));
        };

        if signed_msg.instance_id != *self.instance_id() {
            warn!(
                our_idx,
                ?signed_msg,
                %sender,
                "invalid incoming message: signed instance ID does not match current instance",
            );
            return Err(FaultySender(sender));
        }

        if self.faults.contains_key(&validator_idx) {
            debug!(
                our_idx,
                ?validator_id,
                "ignoring message from faulty validator"
            );
            return Ok(vec![]);
        }

        if signed_msg.round_id > self.current_round.saturating_add(MAX_FUTURE_ROUNDS) {
            debug!(our_idx, ?signed_msg, "dropping message from future round");
            return Ok(vec![]);
        }

        if self.evidence_only {
            debug!(our_idx, ?signed_msg, "received an irrelevant message");
            return Ok(vec![]);
        }

        if let Some(round) = self.round(signed_msg.round_id) {
            if round.contains(&signed_msg.content, validator_idx) {
                debug!(our_idx, ?signed_msg, %sender, "received a duplicated message");
                return Ok(vec![]);
            }
        }

        if !signed_msg.verify_signature(&validator_id) {
            warn!(our_idx, ?signed_msg, %sender, "invalid signature",);
            return Err(FaultySender(sender));
        }

        if let Some((content2, signature2)) = self.detect_fault(&signed_msg) {
            let evidence_msg = Message::Evidence(signed_msg.clone(), content2, signature2);
            let mut outcomes =
                self.handle_fault(signed_msg, validator_id, content2, signature2, now);
            outcomes.push(ProtocolOutcome::CreatedGossipMessage(
                SerializedMessage::from_message(&evidence_msg),
            ));
            return Ok(outcomes);
        }

        if self.faults.contains_key(&signed_msg.validator_idx) {
            debug!(
                our_idx,
                ?signed_msg,
                "dropping message from faulty validator"
            );
            return Ok(vec![]);
        }

        self.record_entry(&ZugWalEntry::SignedMessage(signed_msg.clone()));
        if self.add_content(signed_msg) {
            debug!(round_id = ?self.current_round, "Calling update after add_content");
            Ok(self.update(now))
        } else {
            Ok(vec![])
        }
    }

    /// Verifies an evidence message that is supposed to contain two conflicting sigantures by the
    /// same validator, and then calls `handle_fault`.
    fn handle_evidence(
        &mut self,
        signed_msg: SignedMessage<C>,
        content2: Content<C>,
        signature2: C::Signature,
        sender: NodeId,
        now: Timestamp,
    ) -> Result<ProtocolOutcomes<C>, FaultySender> {
        let our_idx = self.our_idx();
        let validator_idx = signed_msg.validator_idx;
        if let Some(Fault::Direct(..)) = self.faults.get(&validator_idx) {
            return Ok(vec![]); // Validator is already known to be faulty.
        }
        let validator_id = if let Some(validator_id) = self.validators.id(validator_idx) {
            validator_id.clone()
        } else {
            warn!(
                our_idx,
                ?signed_msg,
                %sender,
                "invalid incoming evidence: validator index out of range",
            );
            return Err(FaultySender(sender));
        };
        if signed_msg.instance_id != *self.instance_id() {
            warn!(
                our_idx,
                ?signed_msg,
                %sender,
                "invalid incoming evidence: signed instance ID does not match current instance",
            );
            return Err(FaultySender(sender));
        }
        if !signed_msg.content.contradicts(&content2) {
            warn!(
                our_idx,
                ?signed_msg,
                ?content2,
                %sender,
                "invalid evidence: contents don't conflict",
            );
            return Err(FaultySender(sender));
        }
        if !signed_msg.verify_signature(&validator_id)
            || !signed_msg
                .with(content2, signature2)
                .verify_signature(&validator_id)
        {
            warn!(
                our_idx,
                ?signed_msg,
                ?content2,
                %sender,
                "invalid signature in evidence",
            );
            return Err(FaultySender(sender));
        }
        Ok(self.handle_fault(signed_msg, validator_id, content2, signature2, now))
    }

    /// Checks whether an incoming proposal should be added to the protocol state and starts
    /// validation.
    fn handle_proposal(
        &mut self,
        round_id: RoundId,
        hashed_prop: HashedProposal<C>,
        sender: NodeId,
        now: Timestamp,
    ) -> Result<ProtocolOutcomes<C>, FaultySender> {
        let leader_idx = self.leader(round_id);
        let our_idx = self.our_idx();
        let proposal = hashed_prop.inner();

        macro_rules! log_proposal {
            ($lvl:expr, $prop:expr, $msg:expr $(,)?) => {
                event!(
                    $lvl,
                    our_idx,
                    round_id,
                    parent = $prop.maybe_parent_round_id,
                    timestamp = %$prop.timestamp,
                    leader_idx = leader_idx.0,
                    ?sender,
                    "{}",
                    $msg
                );
            }
        }
        if proposal.maybe_parent_round_id.is_none() && proposal.maybe_block.is_none() {
            // A spin proposal must follow the switch block, so it always has a parent.
            log_proposal!(
                Level::WARN,
                proposal,
                "invalid proposal: spin proposal without a parent",
            );
            return Err(FaultySender(sender));
        }
        if (proposal.maybe_parent_round_id.is_none() || proposal.maybe_block.is_none())
            != proposal.inactive.is_none()
        {
            log_proposal!(
                Level::WARN,
                proposal,
                "invalid proposal: inactive must be present in all except the first and spin proposals",
            );
            return Err(FaultySender(sender));
        }
        if let Some(parent_round_id) = proposal.maybe_parent_round_id {
            if parent_round_id >= round_id {
                log_proposal!(
                    Level::WARN,
                    proposal,
                    "invalid proposal: parent is not from an earlier round",
                );
                return Err(FaultySender(sender));
            }
        }

        if proposal.timestamp > now.saturating_add(self.config.clock_tolerance) {
            log_proposal!(
                Level::TRACE,
                proposal,
                "received a proposal with a timestamp far in the future; dropping",
            );
            return Ok(vec![]);
        }
        if proposal.timestamp > now {
            log_proposal!(
                Level::TRACE,
                proposal,
                "received a proposal with a timestamp slightly in the future",
            );
        }
        if let Some(inactive) = &proposal.inactive {
            if inactive
                .iter()
                .any(|idx| *idx == leader_idx || self.validators.id(*idx).is_none())
            {
                log_proposal!(
                    Level::WARN,
                    proposal,
                    "invalid proposal: invalid inactive validator index",
                );
                return Err(FaultySender(sender));
            }
        }

        if self
            .round(round_id)
            .is_none_or(|round| !round.has_echoes_for_proposal(hashed_prop.hash()))
        {
            log_proposal!(
                Level::DEBUG,
                hashed_prop.inner(),
                "dropping proposal: missing echoes"
            );
            return Ok(vec![]);
        }

        if self.round(round_id).and_then(Round::proposal) == Some(&hashed_prop) {
            log_proposal!(
                Level::DEBUG,
                hashed_prop.inner(),
                "dropping proposal: we already have it"
            );
            return Ok(vec![]);
        }

        let ancestor_values = if let Some(parent_round_id) = hashed_prop.maybe_parent_round_id() {
            if let Some(ancestor_values) = self.ancestor_values(parent_round_id) {
                ancestor_values
            } else {
                log_proposal!(
                    Level::DEBUG,
                    hashed_prop.inner(),
                    "storing proposal for later; still missing ancestors",
                );
                self.proposals_waiting_for_parent
                    .entry(parent_round_id)
                    .or_default()
                    .entry(hashed_prop)
                    .or_default()
                    .insert((round_id, sender));
                return Ok(vec![]);
            }
        } else {
            vec![]
        };

        let mut outcomes = self.validate_proposal(round_id, hashed_prop, ancestor_values, sender);
        debug!(round_id = ?self.current_round, "Calling update after handle_proposal");
        outcomes.extend(self.update(now));
        Ok(outcomes)
    }

    /// Checks that the echo attached to a proposal message is the round leader's echo of exactly
    /// this proposal, signed for this instance and round, and returns the hashed proposal.
    ///
    /// This runs before the echo's signature is verified or anything is added to the protocol
    /// state, and does the cheap checks first: the proposal is only hashed once the echo's fields
    /// are known to be right. An honest leader always sends its own echo of the proposal, so any
    /// mismatch means the message is malformed.
    ///
    /// This is defence in depth: `handle_signed_message` also rejects an echo for another instance,
    /// and `Round::insert_proposal` only stores a proposal the leader has echoed. This check
    /// rejects such messages earlier, before anything is added to the state.
    fn check_proposal_echo(
        &self,
        round_id: RoundId,
        proposal: Proposal<C>,
        echo: &SignedMessage<C>,
    ) -> Result<HashedProposal<C>, &'static str> {
        if echo.instance_id != *self.instance_id() {
            return Err("echo was signed for a different consensus instance");
        }
        if echo.round_id != round_id {
            return Err("echo was signed for a different round");
        }
        if echo.validator_idx != self.leader(round_id) {
            return Err("echo was not signed by the round leader");
        }
        let Content::Echo(echo_hash) = echo.content else {
            return Err("echo is a vote");
        };
        let hashed_prop = HashedProposal::new(proposal);
        if *hashed_prop.hash() != echo_hash {
            return Err("echo is for a different proposal");
        }
        Ok(hashed_prop)
    }

    /// Updates the round's outcome and returns `true` if there is a new quorum of echoes for the
    /// given hash.
    fn check_new_echo_quorum(&mut self, round_id: RoundId, hash: C::Hash) -> bool {
        if self.rounds.contains_key(&round_id)
            && self.rounds[&round_id].quorum_echoes().is_none()
            && self.is_quorum(self.rounds[&round_id].echoes()[&hash].keys().copied())
        {
            self.round_mut(round_id).set_quorum_echoes(hash);
            return true;
        }
        false
    }

    /// Updates the round's outcome and returns `true` if there is a new quorum of votes with the
    /// given value.
    fn check_new_vote_quorum(&mut self, round_id: RoundId, vote: bool) -> bool {
        if self.rounds.contains_key(&round_id)
            && self.rounds[&round_id].quorum_votes().is_none()
            && self.is_quorum(self.rounds[&round_id].votes(vote).keys_some())
        {
            self.round_mut(round_id).set_quorum_votes(vote);
            let our_idx = self.our_idx();
            if !vote {
                info!(our_idx, %round_id, "round is now skippable");
            } else if self.rounds[&round_id].accepted_proposal().is_none() {
                info!(our_idx, %round_id, "round committed; no accepted proposal yet");
            }
            return true;
        }
        false
    }

    /// Adds a signed message to the WAL such that we can avoid double signing upon recovery if the
    /// node shuts down. Returns `true` if the message was added successfully.
    fn record_entry(&mut self, entry: &ZugWalEntry<C>) -> bool {
        match self.write_wal.as_mut().map(|ww| ww.record_entry(entry)) {
            None => false,
            Some(Ok(())) => true,
            Some(Err(err)) => {
                self.active_validator = None;
                self.write_wal = None;
                error!(
                    our_idx = self.our_idx(),
                    %err,
                    "could not record a signed message to the WAL; deactivating"
                );
                false
            }
        }
    }

    /// Consumes all of the signed messages we've previously recorded in our write ahead log, and
    /// sets up the log for appending future messages. If it fails it prints an error log and
    /// the WAL remains `None`: That way we can still observe the protocol but not participate as
    /// a validator.
    pub(crate) fn open_wal(&mut self, wal_file: PathBuf, now: Timestamp) -> ProtocolOutcomes<C> {
        let our_idx = self.our_idx();
        // Open the file for reading.
        let mut read_wal = match ReadWal::<ZugWalEntry<C>>::new(&wal_file) {
            Ok(read_wal) => read_wal,
            Err(err) => {
                error!(our_idx, %err, "could not create a ReadWal using this file");
                return vec![];
            }
        };

        let mut outcomes = vec![];

        // Read all messages recorded in the file.
        loop {
            match read_wal.read_next_entry() {
                Ok(Some(next_entry)) => match next_entry {
                    ZugWalEntry::SignedMessage(next_message) => {
                        if !self.add_content(next_message) {
                            error!(our_idx, "Could not add content from WAL.");
                            return outcomes;
                        }
                    }
                    ZugWalEntry::Proposal(next_proposal, corresponding_round_id) => {
                        if self
                            .round(corresponding_round_id)
                            .and_then(Round::proposal)
                            .map(HashedProposal::inner)
                            == Some(&next_proposal)
                        {
                            warn!(our_idx, "Proposal from WAL is duplicated.");
                            continue;
                        }
                        let mut ancestor_values = vec![];
                        // The number of proposals in the parent's chain, i.e. its height plus one.
                        // Replay doesn't call `update`, so accepted heights aren't known yet.
                        let mut parent_chain_len = 0u64;
                        if let Some(mut round_id) = next_proposal.maybe_parent_round_id {
                            loop {
                                parent_chain_len = parent_chain_len.saturating_add(1);
                                let proposal = if let Some(proposal) =
                                    self.round(round_id).and_then(Round::proposal)
                                {
                                    proposal
                                } else {
                                    error!(our_idx, "Proposal from WAL is missing ancestors.");
                                    return outcomes;
                                };
                                if self.round(round_id).and_then(Round::quorum_echoes)
                                    != Some(*proposal.hash())
                                {
                                    error!(our_idx, "Proposal from WAL has unaccepted ancestor.");
                                    return outcomes;
                                }
                                ancestor_values.extend(proposal.maybe_block().cloned());
                                match proposal.maybe_parent_round_id() {
                                    None => break,
                                    Some(parent_round_id) => round_id = parent_round_id,
                                }
                            }
                        }
                        // A node running an older version may have stored a spin proposal on top
                        // of an ordinary block (or a block on top of the switch block). Skip it
                        // rather than aborting the replay, so our own signed messages that follow
                        // it are still restored.
                        let maybe_parent = next_proposal.maybe_parent_round_id.and_then(|parent| {
                            let parent_proposal = self.round(parent)?.proposal()?;
                            Some((parent_chain_len.saturating_sub(1), parent_proposal))
                        });
                        let is_spin = next_proposal.maybe_block.is_none();
                        if !self.spin_matches_parent(maybe_parent, is_spin) {
                            warn!(
                                our_idx,
                                round_id = corresponding_round_id,
                                is_spin,
                                "Proposal from WAL must be a spin proposal iff its parent is the \
                                switch block or a spin proposal; skipping it."
                            );
                            continue;
                        }
                        if self
                            .round_mut(corresponding_round_id)
                            .insert_proposal(HashedProposal::new(next_proposal.clone()))
                        {
                            self.mark_dirty(corresponding_round_id);
                            if let Some(block) = next_proposal.maybe_block {
                                let block_context =
                                    BlockContext::new(next_proposal.timestamp, ancestor_values);
                                let proposed_block = ProposedBlock::new(block, block_context);
                                outcomes
                                    .push(ProtocolOutcome::HandledProposedBlock(proposed_block));
                            }
                        }
                    }
                    ZugWalEntry::Evidence(
                        conflicting_message,
                        conflicting_message_content,
                        conflicting_signature,
                    ) => {
                        let validator_id = {
                            if let Some(validator_id) =
                                self.validators.id(conflicting_message.validator_idx)
                            {
                                validator_id.clone()
                            } else {
                                warn!(
                                    our_idx,
                                    index = conflicting_message.validator_idx.0,
                                    "No validator present at this index, despite holding \
                                    conflicting messages for it in the WAL"
                                );
                                continue;
                            }
                        };
                        let new_outcomes = self.handle_fault_no_wal(
                            conflicting_message,
                            validator_id,
                            conflicting_message_content,
                            conflicting_signature,
                            now,
                        );
                        // Ignore most outcomes: These have been processed before the restart.
                        outcomes.extend(new_outcomes.into_iter().filter(|outcome| match outcome {
                            ProtocolOutcome::FttExceeded
                            | ProtocolOutcome::WeAreFaulty
                            | ProtocolOutcome::FinalizedBlock(_)
                            | ProtocolOutcome::ValidateConsensusValue { .. }
                            | ProtocolOutcome::HandledProposedBlock(..)
                            | ProtocolOutcome::NewEvidence(_) => true,
                            ProtocolOutcome::SendEvidence(_, _)
                            | ProtocolOutcome::CreatedGossipMessage(_)
                            | ProtocolOutcome::CreatedTargetedMessage(_, _)
                            | ProtocolOutcome::CreatedMessageToRandomPeer(_)
                            | ProtocolOutcome::CreatedRequestToRandomValidator(_)
                            | ProtocolOutcome::ScheduleTimer(_, _)
                            | ProtocolOutcome::QueueAction(_)
                            | ProtocolOutcome::CreateNewBlock(_, _)
                            | ProtocolOutcome::DoppelgangerDetected
                            | ProtocolOutcome::Disconnect(_) => false,
                        }));
                    }
                },
                Ok(None) => {
                    break;
                }
                Err(err) => {
                    error!(
                        our_idx,
                        ?err,
                        "couldn't read a message from the WAL: was this node recently shut down?"
                    );
                    return outcomes; // Not setting WAL file; won't actively participate.
                }
            }
        }

        // Open the file for appending.
        match WriteWal::new(&wal_file) {
            Ok(write_wal) => self.write_wal = Some(write_wal),
            Err(err) => error!(
                our_idx,
                ?err,
                ?wal_file,
                "could not create a WAL using this file"
            ),
        }
        outcomes
    }

    /// Adds a signed message content to the state.
    /// Does not call `update` and does not detect faults.
    fn add_content(&mut self, signed_msg: SignedMessage<C>) -> bool {
        if self.active[signed_msg.validator_idx]
            .as_ref()
            .is_none_or(|old_msg| old_msg.round_id < signed_msg.round_id)
        {
            if self.active[signed_msg.validator_idx].is_none() {
                // We considered this validator inactive until now, and didn't accept proposals that
                // didn't have them in the `inactive` field. Mark all relevant rounds as dirty so
                // that the next `update` call checks all proposals again.
                self.mark_dirty(self.first_non_finalized_round_id);
            }
            // Save the latest signed message for participation tracking purposes.
            self.active[signed_msg.validator_idx] = Some(signed_msg.clone());
        }
        let SignedMessage {
            round_id,
            instance_id: _,
            content,
            validator_idx,
            signature,
        } = signed_msg;
        let our_idx = self.our_idx();
        match content {
            Content::Echo(hash) => {
                if self
                    .round_mut(round_id)
                    .insert_echo(hash, validator_idx, signature)
                {
                    debug!(our_idx, round_id, %hash, validator = validator_idx.0, "inserted echo");
                    self.progress_detected = true;
                    if self.check_new_echo_quorum(round_id, hash) {
                        self.mark_dirty(round_id);
                    }
                    return true;
                }
            }
            Content::Vote(vote) => {
                if self
                    .round_mut(round_id)
                    .insert_vote(vote, validator_idx, signature)
                {
                    debug!(
                        our_idx,
                        round_id,
                        vote,
                        validator = validator_idx.0,
                        "inserted vote"
                    );
                    self.progress_detected = true;
                    if self.check_new_vote_quorum(round_id, vote) {
                        self.mark_dirty(round_id);
                    }
                    return true;
                }
            }
        }
        false
    }

    /// If there is a signature for conflicting content, returns the content and signature.
    fn detect_fault(&self, signed_msg: &SignedMessage<C>) -> Option<(Content<C>, C::Signature)> {
        let round = self.round(signed_msg.round_id)?;
        match &signed_msg.content {
            Content::Echo(hash) => round.echoes().iter().find_map(|(hash2, echo_map)| {
                if hash2 == hash {
                    return None;
                }
                echo_map
                    .get(&signed_msg.validator_idx)
                    .map(|sig| (Content::Echo(*hash2), *sig))
            }),
            Content::Vote(vote) => {
                round.votes(!vote)[signed_msg.validator_idx].map(|sig| (Content::Vote(!vote), sig))
            }
        }
    }

    /// Sets an update timer for the given timestamp, unless an earlier timer is already set.
    fn schedule_update(&mut self, timestamp: Timestamp) -> ProtocolOutcomes<C> {
        debug!(our_idx = self.our_idx(), %timestamp, "schedule update");
        if self.next_scheduled_update > timestamp {
            self.next_scheduled_update = timestamp;
            vec![ProtocolOutcome::ScheduleTimer(timestamp, TIMER_ID_UPDATE)]
        } else {
            vec![]
        }
    }

    /// Updates the state and sends appropriate messages after a signature has been added to a
    /// round.
    fn update(&mut self, now: Timestamp) -> ProtocolOutcomes<C> {
        let mut outcomes = vec![];
        if self.finalized_switch_block() || self.faulty_weight() > self.params.ftt() {
            return outcomes; // This era has ended or the FTT was exceeded.
        }
        if let Some(dirty_round_id) = self.maybe_dirty_round_id {
            for round_id in dirty_round_id.. {
                outcomes.extend(self.update_round(round_id, now));
                if round_id >= self.current_round {
                    break;
                }
            }
        }
        self.maybe_dirty_round_id = None;
        outcomes
    }

    /// Updates a round and sends appropriate messages.
    fn update_round(&mut self, round_id: RoundId, now: Timestamp) -> ProtocolOutcomes<C> {
        self.create_round(round_id);
        let mut outcomes = vec![];
        let mut voted_on_round_outcome = false;

        // If we have a proposal, echo it.
        if let Some(&hash) = self.rounds[&round_id].proposal().map(HashedProposal::hash) {
            outcomes.extend(self.create_and_gossip_message(round_id, Content::Echo(hash)));
        }

        // Update the round outcome if there is a new accepted proposal.
        if self.update_accepted_proposal(round_id) {
            if round_id == self.current_round {
                self.update_proposal_timeout(now);
            }
            // Vote for finalizing this proposal.
            outcomes.extend(self.create_and_gossip_message(round_id, Content::Vote(true)));
            voted_on_round_outcome = true;
            // Proposed descendants of this proposal can now be validated.
            if let Some(proposals) = self.proposals_waiting_for_parent.remove(&round_id) {
                let ancestor_values = self
                    .ancestor_values(round_id)
                    .expect("missing ancestors of accepted proposal");
                for (proposal, rounds_and_senders) in proposals {
                    for (proposal_round_id, sender) in rounds_and_senders {
                        outcomes.extend(self.validate_proposal(
                            proposal_round_id,
                            proposal.clone(),
                            ancestor_values.clone(),
                            sender,
                        ));
                    }
                }
            }
        }

        if round_id == self.current_round {
            let our_idx = self.our_idx();
            let current_round_start = self.current_round_start;
            let current_timeout = current_round_start.saturating_add(self.proposal_timeout());
            if now >= current_timeout {
                debug!(?round_id, "Voting false due to timeout");
                let msg_outcomes = self.create_and_gossip_message(round_id, Content::Vote(false));
                voted_on_round_outcome = true;
                // Only update the proposal timeout if this is the first time we timed out in this
                // round
                if !msg_outcomes.is_empty() {
                    self.update_proposal_timeout(now);
                }
                outcomes.extend(msg_outcomes);
            } else if self.faults.contains_key(&self.leader(round_id)) {
                debug!(?round_id, "Voting false due to faults");
                outcomes.extend(self.create_and_gossip_message(round_id, Content::Vote(false)));
                voted_on_round_outcome = true;
            }
            if self.is_skippable_round(round_id) || self.has_accepted_proposal(round_id) {
                self.current_round_start = Timestamp::MAX;
                self.current_round = self.current_round.saturating_add(1);
                info!(
                    our_idx,
                    round_id = self.current_round,
                    leader = self.leader(self.current_round).0,
                    "started a new round"
                );
            } else if let Some((maybe_parent_round_id, timestamp)) = self.suitable_parent_round(now)
            {
                if now < timestamp {
                    // The first opportunity to make a proposal is in the future; check again at
                    // that time.
                    debug!(our_idx, %now, %timestamp, "update_round - schedule update 1");
                    outcomes.extend(self.schedule_update(timestamp));
                } else if self.current_round_start > now {
                    // A proposal could be made now. Start the timer and propose if leader.
                    self.current_round_start = now;
                    outcomes.extend(self.propose_if_leader(maybe_parent_round_id, now));
                    let current_timeout = self
                        .current_round_start
                        .saturating_add(self.proposal_timeout());
                    if current_timeout > now {
                        debug!(our_idx, %now, %current_timeout, "update_round - schedule update 2");
                        outcomes.extend(self.schedule_update(current_timeout));
                    }
                } else if !voted_on_round_outcome {
                    // If we weren't able to come to a voting conclusion we need to reschedule
                    // the check in future.
                    debug!(round_id, "Scheduling proposal recheck");
                    let updated_timestamp = now.saturating_add(self.proposal_timeout());
                    outcomes.extend(self.schedule_update(updated_timestamp));
                }
            } else {
                error!(our_idx, "No suitable parent for current round");
            }
        }

        // If the round has an accepted proposal and is committed, it is finalized.
        if self.has_accepted_proposal(round_id) && self.is_committed_round(round_id) {
            outcomes.extend(self.finalize_round(round_id));
        }
        outcomes
    }

    /// If a new proposal is accepted in that round, adds it to the round outcome and returns
    /// `true`.
    fn update_accepted_proposal(&mut self, round_id: RoundId) -> bool {
        if self.has_accepted_proposal(round_id) {
            return false; // We already have an accepted proposal.
        }
        let proposal = if let Some(proposal) = self.round(round_id).and_then(Round::proposal) {
            proposal
        } else {
            return false; // We don't have a proposal.
        };
        if self.round(round_id).and_then(Round::quorum_echoes) != Some(*proposal.hash()) {
            return false; // We don't have a quorum of echoes.
        }
        if let Some(inactive) = proposal.inactive() {
            for (idx, _) in self.validators.enumerate_ids() {
                if !inactive.contains(&idx)
                    && self.active[idx].is_none()
                    && !self.faults.contains_key(&idx)
                {
                    // The proposal claims validator idx is active but we haven't seen anything from
                    // them yet.
                    return false;
                }
            }
        }
        let (first_skipped_round_id, rel_height) =
            if let Some(parent_round_id) = proposal.maybe_parent_round_id() {
                if let Some((parent_height, _)) = self
                    .round(parent_round_id)
                    .and_then(Round::accepted_proposal)
                {
                    (
                        parent_round_id.saturating_add(1),
                        parent_height.saturating_add(1),
                    )
                } else {
                    return false; // Parent is not accepted yet.
                }
            } else {
                (0, 0)
            };
        if (first_skipped_round_id..round_id)
            .any(|skipped_round_id| !self.is_skippable_round(skipped_round_id))
        {
            return false; // A skipped round is not skippable yet.
        }

        // We have a proposal with accepted parent, a quorum of echoes, and all rounds since the
        // parent are skippable. That means the proposal is now accepted.
        self.round_mut(round_id)
            .set_accepted_proposal_height(rel_height);
        true
    }

    /// Sends a proposal to the `BlockValidator` component for validation. If no validation is
    /// needed, immediately calls `insert_proposal`.
    fn validate_proposal(
        &mut self,
        round_id: RoundId,
        proposal: HashedProposal<C>,
        ancestor_values: Vec<C::ConsensusValue>,
        sender: NodeId,
    ) -> ProtocolOutcomes<C> {
        let our_idx = self.our_idx();
        if proposal.timestamp() < self.params.start_timestamp() {
            info!(
                our_idx,
                "rejecting proposal with timestamp earlier than era start"
            );
            return vec![];
        }
        if let Some((_, parent_proposal)) = proposal
            .maybe_parent_round_id()
            .and_then(|parent_round_id| self.accepted_proposal(parent_round_id))
        {
            let min_block_time = self.params.min_block_time();
            if proposal.timestamp() < parent_proposal.timestamp().saturating_add(min_block_time) {
                info!(
                    our_idx,
                    "rejecting proposal with timestamp earlier than the parent"
                );
                return vec![];
            }
            if let (Some(inactive), Some(parent_inactive)) =
                (proposal.inactive(), parent_proposal.inactive())
            {
                if !inactive.is_subset(parent_inactive) {
                    info!(
                        our_idx,
                        "rejecting proposal with more inactive validators than parent"
                    );
                    return vec![];
                }
            }
        }
        let maybe_parent = proposal
            .maybe_parent_round_id()
            .and_then(|parent_round_id| self.accepted_proposal(parent_round_id));
        let is_spin = proposal.maybe_block().is_none();
        if !self.spin_matches_parent(maybe_parent, is_spin) {
            info!(
                our_idx,
                is_spin,
                "rejecting proposal: must be a spin proposal iff its parent is the switch block or a spin proposal"
            );
            return vec![];
        }
        let block_context = BlockContext::new(proposal.timestamp(), ancestor_values);
        if let Some(block) = proposal
            .maybe_block()
            .filter(|value| value.needs_validation())
            .cloned()
        {
            self.log_proposal(&proposal, round_id, "requesting proposal validation");
            let proposed_block = ProposedBlock::new(block, block_context);
            if self
                .proposals_waiting_for_validation
                .entry(proposed_block.clone())
                .or_default()
                .insert((round_id, proposal, sender))
            {
                return vec![ProtocolOutcome::ValidateConsensusValue {
                    sender,
                    proposed_block,
                }];
            }
        } else {
            self.log_proposal(&proposal, round_id, "proposal does not need validation");
            if self.round_mut(round_id).insert_proposal(proposal.clone()) {
                self.record_entry(&ZugWalEntry::Proposal(proposal.inner().clone(), round_id));
                self.progress_detected = true;
                self.mark_dirty(round_id);
                if let Some(block) = proposal.maybe_block().cloned() {
                    let proposed_block = ProposedBlock::new(block, block_context);
                    return vec![ProtocolOutcome::HandledProposedBlock(proposed_block)];
                }
            }
        }
        vec![] // Proposal was already known.
    }

    /// Finalizes the round, notifying the rest of the node of the finalized block
    /// if it contained one.
    fn finalize_round(&mut self, round_id: RoundId) -> ProtocolOutcomes<C> {
        let mut outcomes = vec![];
        if round_id < self.first_non_finalized_round_id {
            return outcomes; // This round was already finalized.
        }
        let (relative_height, proposal) = if let Some((height, proposal)) =
            self.round(round_id).and_then(Round::accepted_proposal)
        {
            (height, proposal.clone())
        } else {
            error!(
                our_idx = self.our_idx(),
                round_id, "missing finalized proposal; this is a bug"
            );
            return outcomes;
        };
        if let Some(parent_round_id) = proposal.maybe_parent_round_id() {
            // Output the parent first if it isn't already finalized.
            outcomes.extend(self.finalize_round(parent_round_id));
        }
        for prune_round_id in self.first_non_finalized_round_id..round_id {
            info!(
                our_idx = self.our_idx(),
                round_id = prune_round_id,
                "skipped round"
            );
            self.round_mut(prune_round_id).prune_skipped();
        }
        self.first_non_finalized_round_id = round_id.saturating_add(1);
        let value = if let Some(block) = proposal.maybe_block() {
            block.clone()
        } else {
            return outcomes; // This era's last block is already finalized.
        };
        let proposer = self
            .validators
            .id(self.leader(round_id))
            .expect("validator not found")
            .clone();
        let terminal_block_data = self.accepted_switch_block(round_id).then(|| {
            let inactive_validators = proposal.inactive().map_or_else(Vec::new, |inactive| {
                inactive
                    .iter()
                    .filter_map(|idx| self.validators.id(*idx))
                    .cloned()
                    .collect()
            });
            TerminalBlockData {
                inactive_validators,
            }
        });
        let finalized_block = FinalizedBlock {
            value,
            timestamp: proposal.timestamp(),
            relative_height,
            // Faulty validators are already reported to the era supervisor via
            // validators_with_evidence.
            // TODO: Is this field entirely obsoleted by accusations?
            equivocators: vec![],
            terminal_block_data,
            proposer,
        };
        outcomes.push(ProtocolOutcome::FinalizedBlock(finalized_block));
        outcomes
    }

    /// Makes a new proposal if we are the current round leader.
    fn propose_if_leader(
        &mut self,
        maybe_parent_round_id: Option<RoundId>,
        now: Timestamp,
    ) -> ProtocolOutcomes<C> {
        match &self.active_validator {
            Some(active_validator) if active_validator.idx == self.leader(self.current_round) => {}
            _ => return vec![], // Not the current round leader.
        }
        match self.pending_proposal {
            // We already requested a block to propose.
            Some((_, round_id, _)) if round_id == self.current_round => return vec![],
            _ => {}
        }
        if self.round_mut(self.current_round).has_proposal() {
            return vec![]; // We already made a proposal.
        }
        let ancestor_values = match maybe_parent_round_id {
            Some(parent_round_id)
                if self.accepted_switch_block(parent_round_id)
                    || self.accepted_spin_proposal(parent_round_id) =>
            {
                // One of the ancestors is the switch block, so this proposal has no block.
                return self.create_echo_and_proposal(Proposal::spin(now, parent_round_id));
            }
            Some(parent_round_id) => self
                .ancestor_values(parent_round_id)
                .expect("missing ancestor value"),
            None => vec![],
        };
        // Request a block payload to propose.
        let block_context = BlockContext::new(now, ancestor_values);
        self.pending_proposal = Some((
            block_context.clone(),
            self.current_round,
            maybe_parent_round_id,
        ));
        vec![ProtocolOutcome::CreateNewBlock(
            block_context,
            now.saturating_add(TimeDiff::from_millis(self.proposal_timeout_millis as u64)),
        )]
    }

    /// Creates a new proposal message in the current round, and a corresponding signed echo,
    /// inserts them into our protocol state and gossips them.
    fn create_echo_and_proposal(&mut self, proposal: Proposal<C>) -> ProtocolOutcomes<C> {
        let round_id = self.current_round;
        let hashed_prop = HashedProposal::new(proposal.clone());
        let echo_content = Content::Echo(*hashed_prop.hash());
        let echo = if let Some(echo) = self.create_message(round_id, echo_content) {
            echo
        } else {
            return vec![];
        };
        let prop_msg = Message::Proposal {
            round_id,
            proposal,
            instance_id: *self.instance_id(),
            echo,
        };
        if !self.record_entry(&ZugWalEntry::Proposal(
            hashed_prop.inner().clone(),
            round_id,
        )) {
            error!(
                our_idx = self.our_idx(),
                "could not record own proposal in WAL"
            );
            vec![]
        } else if self.round_mut(round_id).insert_proposal(hashed_prop) {
            self.mark_dirty(round_id);
            vec![ProtocolOutcome::CreatedGossipMessage(
                SerializedMessage::from_message(&prop_msg),
            )]
        } else {
            vec![]
        }
    }

    /// Returns a parent if a block with that parent could be proposed in the current round, and the
    /// earliest possible timestamp for a new proposal.
    fn suitable_parent_round(&self, now: Timestamp) -> Option<(Option<RoundId>, Timestamp)> {
        let min_block_time = self.params.min_block_time();
        let mut maybe_parent = None;
        // We iterate through the rounds before the current one, in reverse order.
        for round_id in (0..self.current_round).rev() {
            if let Some((_, parent)) = self.accepted_proposal(round_id) {
                // All rounds higher than this one are skippable. When the accepted proposal's
                // timestamp is old enough it can be used as a parent.
                let timestamp = parent.timestamp().saturating_add(min_block_time);
                if now >= timestamp {
                    return Some((Some(round_id), timestamp));
                }
                if maybe_parent.is_none_or(|(_, timestamp2)| timestamp2 > timestamp) {
                    maybe_parent = Some((Some(round_id), timestamp));
                }
            }
            if !self.is_skippable_round(round_id) {
                return maybe_parent;
            }
        }
        // All rounds are skippable. When the era starts block 0 can be proposed.
        Some((None, self.params.start_timestamp()))
    }

    /// Returns whether a quorum has voted for `false`.
    fn is_skippable_round(&self, round_id: RoundId) -> bool {
        self.rounds.get(&round_id).and_then(Round::quorum_votes) == Some(false)
    }

    /// Returns whether a quorum has voted for `true`.
    fn is_committed_round(&self, round_id: RoundId) -> bool {
        self.rounds.get(&round_id).and_then(Round::quorum_votes) == Some(true)
    }

    /// Returns whether a round has an accepted proposal.
    fn has_accepted_proposal(&self, round_id: RoundId) -> bool {
        self.round(round_id)
            .and_then(Round::accepted_proposal)
            .is_some()
    }

    /// Returns the accepted proposal, if any, together with its height.
    fn accepted_proposal(&self, round_id: RoundId) -> Option<(u64, &HashedProposal<C>)> {
        self.round(round_id)?.accepted_proposal()
    }

    /// Returns the current proposal timeout as a `TimeDiff`.
    fn proposal_timeout(&self) -> TimeDiff {
        TimeDiff::from_millis(self.proposal_timeout_millis as u64)
    }

    /// Updates our `proposal_timeout` based on the latest measured actual delay from the start of
    /// the current round until a proposal was accepted or we voted to skip the round.
    fn update_proposal_timeout(&mut self, now: Timestamp) {
        let proposal_delay_millis = now.saturating_diff(self.current_round_start).millis() as f64;
        let grace_period_factor = self.config.proposal_grace_period as f64 / 100.0 + 1.0;
        let target_timeout = proposal_delay_millis * grace_period_factor;
        let inertia = self.config.proposal_timeout_inertia as f64;
        let ftt = self.params.ftt().0 as f64 / self.validators.total_weight().0 as f64;
        if target_timeout > self.proposal_timeout_millis {
            self.proposal_timeout_millis *= (1.0 / (inertia * (1.0 - ftt))).exp2();
            self.proposal_timeout_millis = self.proposal_timeout_millis.min(target_timeout);
        } else {
            self.proposal_timeout_millis *= (-1.0 / (inertia * (1.0 + ftt))).exp2();
            let min_timeout = (self.config.proposal_timeout.millis() as f64).max(target_timeout);
            self.proposal_timeout_millis = self.proposal_timeout_millis.max(min_timeout);
        }
        debug!(our_idx = self.our_idx(), %self.proposal_timeout_millis, "proposal timeout updated");
    }

    /// Returns `true` if the given validators, together will all faulty validators, form a quorum.
    fn is_quorum(&self, vidxs: impl Iterator<Item = ValidatorIndex>) -> bool {
        let mut sum = self.faulty_weight();
        let quorum_threshold = self.quorum_threshold();
        if sum > quorum_threshold {
            return true;
        }
        for vidx in vidxs {
            if !self.faults.contains_key(&vidx) {
                sum = sum.saturating_add(self.validators.weight(vidx));
                if sum > quorum_threshold {
                    return true;
                }
            }
        }
        false
    }

    /// Returns the accepted value from the given round and all its ancestors, or `None` if there is
    /// no accepted value in any of those rounds.
    fn ancestor_values(&self, mut round_id: RoundId) -> Option<Vec<C::ConsensusValue>> {
        let mut ancestor_values = vec![];
        loop {
            let (_, proposal) = self.accepted_proposal(round_id)?;
            ancestor_values.extend(proposal.maybe_block().cloned());
            match proposal.maybe_parent_round_id() {
                None => return Some(ancestor_values),
                Some(parent_round_id) => round_id = parent_round_id,
            }
        }
    }

    /// Returns the greatest weight such that two sets of validators with this weight can
    /// intersect in only faulty validators, i.e. have an intersection of weight `<= ftt`. That is
    /// `(total_weight + ftt) / 2`, rounded down. A _quorum_ is any set with a weight strictly
    /// greater than this, so any two quorums have at least one correct validator in common.
    fn quorum_threshold(&self) -> Weight {
        let total_weight = self.validators.total_weight().0;
        let ftt = self.params.ftt().0;
        // sum_overflow is the 33rd bit of the addition's actual result, representing 2^32.
        let (sum, sum_overflow) = total_weight.overflowing_add(ftt);
        if sum_overflow {
            Weight((sum / 2) | 1u64.reverse_bits()) // Add 2^31.
        } else {
            Weight(sum / 2)
        }
    }

    /// Returns the total weight of validators known to be faulty.
    fn faulty_weight(&self) -> Weight {
        self.sum_weights(self.faults.keys())
    }

    /// Returns the sum of the weights of the given validators.
    fn sum_weights<'a>(&self, vidxs: impl Iterator<Item = &'a ValidatorIndex>) -> Weight {
        vidxs.map(|vidx| self.validators.weight(*vidx)).sum()
    }

    /// Retrieves a shared reference to the round.
    fn round(&self, round_id: RoundId) -> Option<&Round<C>> {
        self.rounds.get(&round_id)
    }

    /// Retrieves a mutable reference to the round.
    /// If the round doesn't exist yet, it creates an empty one.
    fn round_mut(&mut self, round_id: RoundId) -> &mut Round<C> {
        match self.rounds.entry(round_id) {
            btree_map::Entry::Occupied(entry) => entry.into_mut(),
            btree_map::Entry::Vacant(entry) => {
                let leader_idx = self.leader_sequence.leader(u64::from(round_id));
                entry.insert(Round::new(self.validators.len(), leader_idx))
            }
        }
    }

    /// Creates a round if it doesn't exist yet.
    fn create_round(&mut self, round_id: RoundId) {
        self.round_mut(round_id); // This creates a round as a side effect.
    }

    /// Marks a round as dirty so that the next `upgrade` call will reevaluate it.
    fn mark_dirty(&mut self, round_id: RoundId) {
        if round_id <= self.current_round
            && self.maybe_dirty_round_id.is_none_or(|r_id| r_id > round_id)
        {
            self.maybe_dirty_round_id = Some(round_id);
        }
    }
}

#[cfg(test)]
impl<C: Context + 'static> Zug<C> {
    /// Returns the index of the given validator in this instance, if it is one.
    pub(crate) fn validator_index(&self, validator_id: &C::ValidatorId) -> Option<ValidatorIndex> {
        self.validators.get_index(validator_id)
    }

    /// Returns the id of the validator leading the round the instance is currently in, if known.
    pub(crate) fn current_round_leader(&self) -> Option<&C::ValidatorId> {
        self.validators.id(self.leader(self.current_round))
    }

    /// Returns whether the instance is currently in a round led by `validator_id` for which it has
    /// not yet seen a proposal - i.e. it is waiting for that validator to propose. This is the
    /// window in which an impersonating proposer can step in.
    pub(crate) fn is_awaiting_proposal_from(&self, validator_id: &C::ValidatorId) -> bool {
        self.current_round_leader() == Some(validator_id)
            && self
                .round(self.current_round)
                .is_none_or(|round| !round.has_proposal())
    }

    /// Returns the first round, at or after the current round and within `lookahead` rounds, whose
    /// leader is the given validator, if any.
    pub(crate) fn next_round_led_by(
        &self,
        validator_idx: ValidatorIndex,
        lookahead: RoundId,
    ) -> Option<RoundId> {
        (self.current_round..=self.current_round.saturating_add(lookahead))
            .find(|round_id| self.leader(*round_id) == validator_idx)
    }

    /// Builds the wire message an impersonated round leader would send to propose `block`: a
    /// proposal for the next round led by `leader_idx` (within `lookahead` rounds), chained to a
    /// suitable parent so it can actually extend and finalize the chain, together with the
    /// leader's echo of it signed with `leader_secret`.
    ///
    /// Returns the chosen round id and the serialized message, or `None` if `leader_idx` does not
    /// lead a round within the lookahead. This lets tests impersonate a (possibly Byzantine)
    /// proposer from outside the node while producing a proposal the honest nodes will treat
    /// exactly like a real one.
    pub(crate) fn signed_proposal_message(
        &self,
        leader_idx: ValidatorIndex,
        lookahead: RoundId,
        now: Timestamp,
        block: C::ConsensusValue,
        leader_secret: &C::ValidatorSecret,
    ) -> Option<(RoundId, SerializedMessage)> {
        let round_id = self.next_round_led_by(leader_idx, lookahead)?;

        // Chain the proposal to the same parent a real leader would pick, so the honest nodes can
        // finalize it on top of the existing chain rather than treating it as a stray first block.
        let (maybe_parent_round_id, timestamp) = self
            .suitable_parent_round(now)
            .unwrap_or((None, self.params.start_timestamp()));
        let maybe_parent_round_id = maybe_parent_round_id.filter(|parent| *parent < round_id);

        // A proposer is by definition active, so the leader must not appear in `inactive`; mirror
        // the `propose` logic otherwise (validators with no signed message yet, and not faulty).
        let inactive: std::collections::BTreeSet<ValidatorIndex> = self
            .validators
            .enumerate_ids()
            .map(|(idx, _)| idx)
            .filter(|idx| {
                self.active[*idx].is_none() && !self.faults.contains_key(idx) && *idx != leader_idx
            })
            .collect();

        let proposal: Proposal<C> = Proposal {
            timestamp,
            maybe_block: Some(block),
            maybe_parent_round_id,
            inactive: maybe_parent_round_id.map(|_| inactive),
        };
        let message = self.leader_proposal_message(round_id, proposal, leader_idx, leader_secret);
        Some((round_id, message))
    }

    /// Builds the wire message an impersonated round leader would send to propose a _spin_
    /// (block-less) proposal for the next round led by `leader_idx` (within `lookahead` rounds),
    /// chained to the same parent a real leader would pick, together with the leader's echo of it
    /// signed with `leader_secret`.
    ///
    /// An honest leader only proposes a spin proposal when the parent is a switch block or another
    /// spin proposal (see `propose_if_leader`). This helper deliberately does not check that, so
    /// tests can model a Byzantine leader proposing a spin proposal on top of an ordinary block.
    ///
    /// Returns the chosen round id, the parent round id and the serialized message, or `None` if
    /// `leader_idx` does not lead a round within the lookahead or there is no accepted parent.
    pub(crate) fn signed_spin_proposal_message(
        &self,
        leader_idx: ValidatorIndex,
        lookahead: RoundId,
        now: Timestamp,
        leader_secret: &C::ValidatorSecret,
    ) -> Option<(RoundId, RoundId, SerializedMessage)> {
        let round_id = self.next_round_led_by(leader_idx, lookahead)?;
        let (maybe_parent_round_id, timestamp) = self.suitable_parent_round(now)?;
        let parent_round_id = maybe_parent_round_id.filter(|parent| *parent < round_id)?;
        let proposal = Proposal::spin(timestamp, parent_round_id);
        let message = self.leader_proposal_message(round_id, proposal, leader_idx, leader_secret);
        Some((round_id, parent_round_id, message))
    }

    /// Returns whether the proposal accepted in the given round is a switch block.
    pub(crate) fn is_accepted_switch_block(&self, round_id: RoundId) -> bool {
        self.accepted_switch_block(round_id)
    }

    /// Returns whether this instance considers the era's switch block finalized, i.e. whether it
    /// has stopped making progress in this era.
    pub(crate) fn has_finalized_switch_block(&self) -> bool {
        self.finalized_switch_block()
    }

    /// Wraps `proposal` in a `Message::Proposal` for `round_id`, together with the leader's echo
    /// of it signed with `leader_secret`.
    fn leader_proposal_message(
        &self,
        round_id: RoundId,
        proposal: Proposal<C>,
        leader_idx: ValidatorIndex,
        leader_secret: &C::ValidatorSecret,
    ) -> SerializedMessage {
        let echo = SignedMessage::sign_new(
            round_id,
            *self.instance_id(),
            Content::Echo(proposal.hash()),
            leader_idx,
            leader_secret,
        );
        SerializedMessage::from_message(&Message::Proposal {
            round_id,
            instance_id: *self.instance_id(),
            proposal,
            echo,
        })
    }
}

impl<C> ConsensusProtocol<C> for Zug<C>
where
    C: Context + 'static,
{
    fn handle_message(
        &mut self,
        _rng: &mut NodeRng,
        sender: NodeId,
        msg: SerializedMessage,
        now: Timestamp,
    ) -> ProtocolOutcomes<C> {
        let our_idx = self.our_idx();
        match msg.deserialize_incoming() {
            Err(err) => {
                warn!(%sender, %err, "failed to deserialize Zug message");
                vec![ProtocolOutcome::Disconnect(sender)]
            }
            Ok(zug_msg) if zug_msg.instance_id() != self.instance_id() => {
                let instance_id = zug_msg.instance_id();
                warn!(our_idx, ?instance_id, %sender, "wrong instance ID; disconnecting");
                vec![ProtocolOutcome::Disconnect(sender)]
            }
            Ok(Message::SyncResponse(sync_response)) => {
                self.handle_sync_response(sync_response, sender, now)
            }
            Ok(Message::Proposal {
                round_id,
                instance_id: _,
                proposal,
                echo,
            }) => {
                debug!(our_idx, %sender, %proposal, %round_id, "handling proposal with echo");

                let hashed_prop = match self.check_proposal_echo(round_id, proposal, &echo) {
                    Ok(hashed_prop) => hashed_prop,
                    Err(reason) => {
                        warn!(
                            our_idx,
                            %sender,
                            round_id,
                            ?echo,
                            reason,
                            "invalid proposal message; disconnecting"
                        );
                        return vec![ProtocolOutcome::Disconnect(sender)];
                    }
                };

                let outcomes = || {
                    let mut outcomes = self.handle_signed_message(echo, sender, now)?;
                    outcomes.extend(self.handle_proposal(round_id, hashed_prop, sender, now)?);
                    Ok(outcomes)
                };

                outcomes_or_disconnect(outcomes())
            }
            Ok(Message::Signed(signed_msg)) => {
                outcomes_or_disconnect(self.handle_signed_message(signed_msg, sender, now))
            }
            Ok(Message::Evidence(signed_msg, content2, signature2)) => outcomes_or_disconnect(
                self.handle_evidence(signed_msg, content2, signature2, sender, now),
            ),
        }
    }

    /// Handles an incoming request message and returns an optional response.
    fn handle_request_message(
        &mut self,
        _rng: &mut NodeRng,
        sender: NodeId,
        msg: SerializedMessage,
        _now: Timestamp,
    ) -> (ProtocolOutcomes<C>, Option<SerializedMessage>) {
        let our_idx = self.our_idx();
        match msg.deserialize_incoming::<SyncRequest<C>>() {
            Err(err) => {
                warn!(
                    our_idx,
                    %sender,
                    %err,
                    "could not deserialize Zug message"
                );
                (vec![ProtocolOutcome::Disconnect(sender)], None)
            }
            Ok(sync_request) if sync_request.instance_id != *self.instance_id() => {
                let instance_id = sync_request.instance_id;
                warn!(our_idx, ?instance_id, %sender, "wrong instance ID; disconnecting");
                (vec![ProtocolOutcome::Disconnect(sender)], None)
            }
            Ok(sync_request) => self.handle_sync_request(sync_request, sender),
        }
    }

    /// Handles the firing of various timers in the protocol.
    fn handle_timer(
        &mut self,
        timestamp: Timestamp,
        now: Timestamp,
        timer_id: TimerId,
        rng: &mut NodeRng,
    ) -> ProtocolOutcomes<C> {
        match timer_id {
            TIMER_ID_SYNC_PEER => self.handle_sync_peer_timer(now, rng),
            TIMER_ID_UPDATE => {
                if timestamp >= self.next_scheduled_update {
                    self.next_scheduled_update = Timestamp::MAX;
                }
                let current_round = self.current_round;
                self.mark_dirty(current_round);
                debug!(?current_round, "TIMER_ID_UPDATE");
                self.update(now)
            }
            TIMER_ID_LOG_PARTICIPATION => {
                self.log_participation();
                match self.config.log_participation_interval {
                    Some(interval) if !self.evidence_only && !self.finalized_switch_block() => {
                        vec![ProtocolOutcome::ScheduleTimer(
                            now.saturating_add(interval),
                            timer_id,
                        )]
                    }
                    _ => vec![],
                }
            }
            // TIMER_ID_VERTEX_WITH_FUTURE_TIMESTAMP => {
            //     self.synchronizer.add_past_due_stored_vertices(now)
            // }
            timer_id => {
                error!(
                    our_idx = self.our_idx(),
                    timer_id = timer_id.0,
                    "unexpected timer ID"
                );
                vec![]
            }
        }
    }

    fn handle_is_current(&self, now: Timestamp) -> ProtocolOutcomes<C> {
        let mut outcomes = vec![];
        if let Some(interval) = self.config.sync_state_interval {
            outcomes.push(ProtocolOutcome::ScheduleTimer(
                now.max(self.params.start_timestamp())
                    .saturating_add(interval),
                TIMER_ID_SYNC_PEER,
            ));
        }
        if let Some(interval) = self.config.log_participation_interval {
            outcomes.push(ProtocolOutcome::ScheduleTimer(
                now.max(self.params.start_timestamp())
                    .saturating_add(interval),
                TIMER_ID_LOG_PARTICIPATION,
            ));
        }
        outcomes
    }

    fn handle_action(&mut self, action_id: ActionId, now: Timestamp) -> ProtocolOutcomes<C> {
        error!(our_idx = self.our_idx(), ?action_id, %now, "unexpected action");
        vec![]
    }

    fn propose(&mut self, proposed_block: ProposedBlock<C>, now: Timestamp) -> ProtocolOutcomes<C> {
        let maybe_parent_round_id = if let Some((block_context, round_id, maybe_parent_round_id)) =
            self.pending_proposal.take()
        {
            if block_context != *proposed_block.context() || round_id != self.current_round {
                warn!(our_idx = self.our_idx(), %proposed_block, "skipping outdated proposal");
                self.pending_proposal = Some((block_context, round_id, maybe_parent_round_id));
                return vec![];
            }
            maybe_parent_round_id
        } else {
            error!(our_idx = self.our_idx(), "unexpected call to propose");
            return vec![];
        };
        let inactive = self
            .validators
            .enumerate_ids()
            .map(|(idx, _)| idx)
            .filter(|idx| self.active[*idx].is_none() && !self.faults.contains_key(idx));
        let proposal = Proposal::with_block(&proposed_block, maybe_parent_round_id, inactive);
        let mut outcomes = self.create_echo_and_proposal(proposal);
        let round_id = self.current_round;
        warn!(?round_id, "Calling update after proposal");
        outcomes.extend(self.update(now));
        outcomes
    }

    fn resolve_validity(
        &mut self,
        proposed_block: ProposedBlock<C>,
        valid: bool,
        now: Timestamp,
    ) -> ProtocolOutcomes<C> {
        let rounds_and_node_ids = self
            .proposals_waiting_for_validation
            .remove(&proposed_block)
            .into_iter()
            .flatten();
        let mut outcomes = vec![];
        if valid {
            for (round_id, proposal, _sender) in rounds_and_node_ids {
                info!(our_idx = self.our_idx(), %round_id, %proposal, "handling valid proposal");
                if self.round_mut(round_id).insert_proposal(proposal.clone()) {
                    self.record_entry(&ZugWalEntry::Proposal(proposal.into_inner(), round_id));
                    self.mark_dirty(round_id);
                    self.progress_detected = true;
                    outcomes.push(ProtocolOutcome::HandledProposedBlock(
                        proposed_block.clone(),
                    ));
                }
            }
            outcomes.extend(self.update(now));
        } else {
            for (round_id, proposal, sender) in rounds_and_node_ids {
                // We don't disconnect from the faulty sender here: The block validator considers
                // the value "invalid" even if it just couldn't download the deploys, which could
                // just be because the original sender went offline.
                let validator_index = self.leader(round_id).0;
                info!(
                    our_idx = self.our_idx(),
                    %validator_index,
                    %round_id,
                    %sender,
                    %proposal,
                    "dropping invalid proposal"
                );
            }
        }
        outcomes
    }

    fn activate_validator(
        &mut self,
        our_id: C::ValidatorId,
        secret: C::ValidatorSecret,
        now: Timestamp,
        wal_file: Option<PathBuf>,
    ) -> ProtocolOutcomes<C> {
        let mut outcomes = vec![];
        if self.write_wal.is_none() {
            if let Some(wal_file) = wal_file {
                outcomes.extend(self.open_wal(wal_file, now));
            }
            if self.write_wal.is_none() {
                error!(?our_id, "missing WAL file; not activating");
                return vec![];
            }
        }
        if let Some(idx) = self.validators.get_index(&our_id) {
            if self.faults.contains_key(&idx) {
                error!(our_idx = idx.0, "we are faulty; not activating");
                return outcomes;
            }
            info!(our_idx = idx.0, "start voting");
            self.active_validator = Some(ActiveValidator { idx, secret });
            debug!(
                our_idx = idx.0,
                %now,
                start_timestamp=%self.params.start_timestamp(),
                "activate_validator - schedule update"
            );
            outcomes.extend(self.schedule_update(self.params.start_timestamp().max(now)));
        } else {
            error!(
                ?our_id,
                "we are not a validator in this era; not activating"
            );
        }
        outcomes
    }

    fn deactivate_validator(&mut self) {
        self.active_validator = None;
    }

    fn set_evidence_only(&mut self) {
        self.evidence_only = true;
        self.rounds.clear();
        self.proposals_waiting_for_parent.clear();
        self.proposals_waiting_for_validation.clear();
    }

    fn has_evidence(&self, vid: &C::ValidatorId) -> bool {
        self.validators
            .get_index(vid)
            .and_then(|idx| self.faults.get(&idx))
            .is_some_and(Fault::is_direct)
    }

    fn mark_faulty(&mut self, vid: &C::ValidatorId) {
        if let Some(idx) = self.validators.get_index(vid) {
            self.faults.entry(idx).or_insert(Fault::Indirect);
        }
    }

    fn send_evidence(&self, peer: NodeId, vid: &C::ValidatorId) -> ProtocolOutcomes<C> {
        self.validators
            .get_index(vid)
            .and_then(|idx| self.faults.get(&idx))
            .cloned()
            .map(|fault| match fault {
                Fault::Direct(msg, content, sign) => {
                    vec![ProtocolOutcome::CreatedTargetedMessage(
                        SerializedMessage::from_message(&Message::Evidence(msg, content, sign)),
                        peer,
                    )]
                }
                _ => vec![],
            })
            .unwrap_or_default()
    }

    fn set_paused(&mut self, paused: bool, now: Timestamp) -> ProtocolOutcomes<C> {
        if self.paused && !paused {
            info!(
                our_idx = self.our_idx(),
                current_round = self.current_round,
                "unpausing consensus"
            );
            self.paused = paused;
            // Reset the timeout to give the proposer another chance, after the pause.
            self.current_round_start = Timestamp::MAX;
            let round_id = self.current_round;
            self.mark_dirty(round_id);
            debug!(?round_id, "Calling update after unpausing");
            self.update(now)
        } else {
            if self.paused != paused {
                info!(
                    our_idx = self.our_idx(),
                    current_round = self.current_round,
                    "pausing consensus"
                );
            }
            self.paused = paused;
            vec![]
        }
    }

    fn validators_with_evidence(&self) -> Vec<&C::ValidatorId> {
        self.faults
            .iter()
            .filter(|(_, fault)| fault.is_direct())
            .filter_map(|(vidx, _)| self.validators.id(*vidx))
            .collect()
    }

    fn as_any(&self) -> &dyn Any {
        self
    }

    fn is_active(&self) -> bool {
        self.active_validator.is_some()
    }

    fn instance_id(&self) -> &C::InstanceId {
        self.params.instance_id()
    }

    fn next_round_length(&self) -> Option<TimeDiff> {
        Some(self.params.min_block_time())
    }
}

fn outcomes_or_disconnect<C: Context>(
    result: Result<ProtocolOutcomes<C>, FaultySender>,
) -> ProtocolOutcomes<C> {
    result.unwrap_or_else(|sender| vec![ProtocolOutcome::Disconnect(sender.0)])
}

mod specimen_support {
    use std::collections::BTreeSet;

    use crate::{
        components::consensus::{utils::ValidatorIndex, ClContext},
        utils::specimen::{
            btree_map_distinct_from_prop, btree_set_distinct_from_prop, largest_variant,
            vec_prop_specimen, Cache, LargeUniqueSequence, LargestSpecimen, SizeEstimator,
        },
    };

    use super::{
        message::{
            Content, ContentDiscriminants, Message, MessageDiscriminants, SignedMessage,
            SyncResponse,
        },
        proposal::Proposal,
        SyncRequest,
    };

    impl LargestSpecimen for Message<ClContext> {
        fn largest_specimen<E: SizeEstimator>(estimator: &E, cache: &mut Cache) -> Self {
            largest_variant::<Self, MessageDiscriminants, _, _>(
                estimator,
                |variant| match variant {
                    MessageDiscriminants::SyncResponse => {
                        Message::SyncResponse(LargestSpecimen::largest_specimen(estimator, cache))
                    }
                    MessageDiscriminants::Proposal => Message::Proposal {
                        round_id: LargestSpecimen::largest_specimen(estimator, cache),
                        instance_id: LargestSpecimen::largest_specimen(estimator, cache),
                        proposal: LargestSpecimen::largest_specimen(estimator, cache),
                        echo: LargestSpecimen::largest_specimen(estimator, cache),
                    },
                    MessageDiscriminants::Signed => {
                        Message::Signed(LargestSpecimen::largest_specimen(estimator, cache))
                    }
                    MessageDiscriminants::Evidence => Message::Evidence(
                        LargestSpecimen::largest_specimen(estimator, cache),
                        LargestSpecimen::largest_specimen(estimator, cache),
                        LargestSpecimen::largest_specimen(estimator, cache),
                    ),
                },
            )
        }
    }

    impl LargestSpecimen for SyncRequest<ClContext> {
        fn largest_specimen<E: SizeEstimator>(estimator: &E, cache: &mut Cache) -> Self {
            SyncRequest {
                round_id: LargestSpecimen::largest_specimen(estimator, cache),
                proposal_hash: LargestSpecimen::largest_specimen(estimator, cache),
                has_proposal: LargestSpecimen::largest_specimen(estimator, cache),
                first_validator_idx: LargestSpecimen::largest_specimen(estimator, cache),
                echoes: LargestSpecimen::largest_specimen(estimator, cache),
                true_votes: LargestSpecimen::largest_specimen(estimator, cache),
                false_votes: LargestSpecimen::largest_specimen(estimator, cache),
                active: LargestSpecimen::largest_specimen(estimator, cache),
                faulty: LargestSpecimen::largest_specimen(estimator, cache),
                instance_id: LargestSpecimen::largest_specimen(estimator, cache),
                sync_id: LargestSpecimen::largest_specimen(estimator, cache),
            }
        }
    }

    impl<E> LargeUniqueSequence<E> for ValidatorIndex
    where
        E: SizeEstimator,
    {
        fn large_unique_sequence(
            _estimator: &E,
            count: usize,
            _cache: &mut Cache,
        ) -> BTreeSet<Self> {
            Iterator::map((0..u32::MAX).rev(), ValidatorIndex::from)
                .take(count)
                .collect()
        }
    }

    impl LargestSpecimen for SyncResponse<ClContext> {
        fn largest_specimen<E: SizeEstimator>(estimator: &E, cache: &mut Cache) -> Self {
            SyncResponse {
                round_id: LargestSpecimen::largest_specimen(estimator, cache),
                proposal_or_hash: LargestSpecimen::largest_specimen(estimator, cache),
                echo_sigs: btree_map_distinct_from_prop(estimator, "validator_count", cache),
                true_vote_sigs: btree_map_distinct_from_prop(estimator, "validator_count", cache),
                false_vote_sigs: btree_map_distinct_from_prop(estimator, "validator_count", cache),
                signed_messages: vec_prop_specimen(estimator, "validator_count", cache),
                evidence: vec_prop_specimen(estimator, "validator_count", cache),
                instance_id: LargestSpecimen::largest_specimen(estimator, cache),
                sync_id: LargestSpecimen::largest_specimen(estimator, cache),
            }
        }
    }

    impl LargestSpecimen for Proposal<ClContext> {
        fn largest_specimen<E: SizeEstimator>(estimator: &E, cache: &mut Cache) -> Self {
            Proposal {
                timestamp: LargestSpecimen::largest_specimen(estimator, cache),
                maybe_block: LargestSpecimen::largest_specimen(estimator, cache),
                maybe_parent_round_id: LargestSpecimen::largest_specimen(estimator, cache),
                inactive: Some(btree_set_distinct_from_prop(
                    estimator,
                    "validator_count",
                    cache,
                )),
            }
        }
    }

    impl LargestSpecimen for ValidatorIndex {
        fn largest_specimen<E: SizeEstimator>(estimator: &E, cache: &mut Cache) -> Self {
            u32::largest_specimen(estimator, cache).into()
        }
    }

    impl LargestSpecimen for SignedMessage<ClContext> {
        fn largest_specimen<E: SizeEstimator>(estimator: &E, cache: &mut Cache) -> Self {
            SignedMessage::sign_new(
                LargestSpecimen::largest_specimen(estimator, cache),
                LargestSpecimen::largest_specimen(estimator, cache),
                LargestSpecimen::largest_specimen(estimator, cache),
                LargestSpecimen::largest_specimen(estimator, cache),
                &LargestSpecimen::largest_specimen(estimator, cache),
            )
        }
    }

    impl LargestSpecimen for Content<ClContext> {
        fn largest_specimen<E: SizeEstimator>(estimator: &E, cache: &mut Cache) -> Self {
            if let Some(item) = cache.get::<Self>() {
                return *item;
            }

            let item = largest_variant::<Self, ContentDiscriminants, _, _>(estimator, |variant| {
                match variant {
                    ContentDiscriminants::Echo => {
                        Content::Echo(LargestSpecimen::largest_specimen(estimator, cache))
                    }
                    ContentDiscriminants::Vote => {
                        Content::Vote(LargestSpecimen::largest_specimen(estimator, cache))
                    }
                }
            });
            *cache.set(item)
        }
    }
}

mod registered_sync {
    use crate::{
        types::{DataSize, NodeRng},
        utils::specimen::{Cache, LargestSpecimen, SizeEstimator},
    };
    use casper_types::{TimeDiff, Timestamp};
    use rand::Rng as _;
    use serde::{Deserialize, Serialize};
    use std::collections::BTreeMap;

    #[derive(Default, DataSize, Clone, Serialize, Deserialize, Debug, PartialEq, Eq, Hash)]
    pub struct RegisteredSync(BTreeMap<RandomId, Timestamp>);

    #[derive(
        DataSize, Copy, Clone, Serialize, Deserialize, Debug, PartialEq, Eq, Hash, Ord, PartialOrd,
    )]
    pub struct RandomId(u64);

    impl RegisteredSync {
        /// Prunes entries older than one minute.
        fn prune_old(&mut self) {
            const ONE_MIN: TimeDiff = TimeDiff::from_seconds(60);

            self.0.retain(|_, timestamp| timestamp.elapsed() < ONE_MIN);
        }

        pub fn create_and_register_new_id(&mut self, rng: &mut NodeRng) -> RandomId {
            self.prune_old();

            let id = loop {
                let id = RandomId::new(rng);

                if self.0.contains_key(&id) == false {
                    break id;
                }
            };

            self.0.insert(id, Timestamp::now());

            id
        }

        /// Tries and remove the random ID from the stored IDs and returns it if it was present.
        pub fn try_remove_id(&mut self, id: RandomId) -> Option<RandomId> {
            self.0.remove(&id)?;

            Some(id)
        }
    }

    impl RandomId {
        pub fn new(rng: &mut NodeRng) -> Self {
            RandomId(rng.gen())
        }
    }

    impl LargestSpecimen for RandomId {
        fn largest_specimen<E: SizeEstimator>(_estimator: &E, _cache: &mut Cache) -> Self {
            RandomId(u64::MAX)
        }
    }
}
