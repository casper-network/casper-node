use std::{
    collections::{hash_map::Entry, BTreeSet, HashMap, HashSet},
    fmt::{self, Debug, Display, Formatter},
    iter, mem,
};

use datasize::DataSize;
use tracing::{debug, error, info, warn};

use casper_storage::block_store::types::has_subjective_expiration;
use casper_types::{
    Approval, ApprovalsHash, Chainspec, EvmConfig, FinalitySignatureId, TimeDiff, Timestamp,
    TransactionConfig, TransactionHash, TransactionId,
};

use crate::{
    components::consensus::{ClContext, ProposedBlock},
    effect::{requests::BlockValidationResult, Responder},
    types::{
        appendable_block::{AddError, AppendableBlock},
        may_reserve, subjective_ttl, InvalidProposalError, NodeId, ProposedReservation,
        ProposedReservations, TransactionFootprint,
    },
};

/// The state of a peer which claims to be a holder of the transactions.
#[derive(Clone, Copy, Eq, PartialEq, DataSize, Debug)]
pub(super) enum HolderState {
    /// No fetch attempt has been made using this peer.
    Unasked,
    /// At least one fetch attempt has been made and no fetch attempts have failed when using this
    /// peer.
    Asked,
    /// At least one fetch attempt has failed when using this peer.
    Failed,
}

/// The return type of `BlockValidationState::add_responder`.
pub(super) enum AddResponderResult {
    /// The responder was added, meaning validation is still ongoing.
    Added,
    /// Validation is completed, so the responder should be called with the provided value.
    ValidationCompleted {
        responder: Responder<BlockValidationResult>,
        response_to_send: BlockValidationResult,
    },
}

/// How long after a transaction with a subjective expiration expired by this node's own record a
/// block may be proposed with it without this showing the proposer to be misbehaving: nodes record
/// different timestamps, depending on when they first learned about the transaction.
pub(super) const SUBJECTIVE_EXPIRY_GRACE_PERIOD: TimeDiff = TimeDiff::from_seconds(5 * 60);

/// A proposed transaction which still needs to be fetched.
#[derive(Clone, Copy, Eq, PartialEq, Debug)]
pub(super) struct MissingTransaction {
    pub(super) transaction_id: TransactionId,
    /// Expiration info isn't part of the signed payload for some transactions: for those, the
    /// timestamp and TTL the proposal includes the transaction with.
    pub(super) subjective_expiration_data: Option<(Timestamp, TimeDiff)>,
}

/// The return type of `BlockValidationState::start_fetching`.
#[derive(Eq, PartialEq, Debug)]
pub(super) enum MaybeStartFetching {
    /// Should start a new round of fetches.
    Start {
        holder: NodeId,
        missing_transactions: HashMap<TransactionHash, MissingTransaction>,
        missing_signatures: HashSet<FinalitySignatureId>,
    },
    /// No new round of fetches should be started as one is already in progress.
    Ongoing,
    /// We still have missing transactions, but all holders have failed.
    Unable,
    /// Validation has succeeded already.
    ValidationSucceeded,
    /// Validation has failed already.
    ValidationFailed,
}

#[derive(Clone, Eq, PartialEq, DataSize, Debug)]
pub(super) struct ApprovalInfo {
    approvals: BTreeSet<Approval>,
    /// The id the transaction is fetched by: its hash and the hash of `approvals`.
    transaction_id: TransactionId,
    /// Expiration info isn't part of the signed payload for some transactions - we need to track
    /// the node's subjective idea of their expiration separately. For those, the timestamp and TTL
    /// the proposal includes the transaction with.
    subjective_expiration_data: Option<(Timestamp, TimeDiff)>,
}

impl ApprovalInfo {
    fn new(
        approvals: BTreeSet<Approval>,
        transaction_id: TransactionId,
        subjective_expiration_data: Option<(Timestamp, TimeDiff)>,
    ) -> Self {
        ApprovalInfo {
            approvals,
            transaction_id,
            subjective_expiration_data,
        }
    }
}

/// State of the current process of block validation.
///
/// Tracks whether there are transactions still missing and who is interested in the final
/// result.
#[allow(clippy::large_enum_variant)]
#[derive(DataSize, Debug)]
pub(super) enum BlockValidationState {
    /// The validity is not yet decided.
    InProgress {
        /// Appendable block ensuring that the transactions satisfy the validity conditions.
        appendable_block: AppendableBlock,
        /// The set of approvals contains approvals from transactions that would be finalized with
        /// the block.
        missing_transactions: HashMap<TransactionHash, ApprovalInfo>,
        /// The set of finality signatures for past blocks cited in this block.
        missing_signatures: HashSet<FinalitySignatureId>,
        /// The set of peers which each claim to hold all the transactions.
        holders: HashMap<NodeId, HolderState>,
        /// The proposal's transactions which may reserve resources, in block order.
        reserving_transactions: Vec<TransactionHash>,
        /// The reservations of those of `reserving_transactions` added so far which reserve
        /// resources or consume account nonces.
        reservations: HashMap<TransactionHash, ProposedReservation>,
        /// A list of responders that are awaiting an answer.
        responders: Vec<Responder<BlockValidationResult>>,
    },
    /// The proposed block with the given timestamp is valid.
    Valid {
        timestamp: Timestamp,
        /// The proposal's transactions which reserve resources or consume account nonces, in
        /// block order.
        reservations: ProposedReservations,
    },
    /// The proposed block with the given timestamp is invalid, and the validation error.
    ///
    /// Note that only hard failures in validation will result in this state.  For soft failures,
    /// like failing to fetch from a peer, the state will remain `Unknown`, even if there are no
    /// more peers to ask, since more peers could be provided before this `BlockValidationState` is
    /// purged.
    Invalid {
        timestamp: Timestamp,
        error: Box<InvalidProposalError>,
    },
}

/// Returns the reservations of `reserving_transactions`, in their order, taking them from
/// `reservations`.
fn in_block_order(
    reserving_transactions: &[TransactionHash],
    reservations: &mut HashMap<TransactionHash, ProposedReservation>,
) -> ProposedReservations {
    reserving_transactions
        .iter()
        .filter_map(|transaction_hash| reservations.remove(transaction_hash))
        .collect()
}

pub(super) type MaybeBlockValidationStateResponder = Option<Responder<BlockValidationResult>>;

impl BlockValidationState {
    /// Returns a new `BlockValidationState`.
    ///
    /// If the new state is `Valid` or `Invalid`, the provided responder is also returned so it can
    /// be actioned.
    pub(super) fn new(
        proposed_block: &ProposedBlock<ClContext>,
        missing_signatures: HashSet<FinalitySignatureId>,
        sender: NodeId,
        responder: Responder<BlockValidationResult>,
        current_gas_price: u8,
        chainspec: &Chainspec,
    ) -> (Self, MaybeBlockValidationStateResponder) {
        let transaction_count = proposed_block.transaction_count();
        if transaction_count == 0 && missing_signatures.is_empty() {
            let state = BlockValidationState::Valid {
                timestamp: proposed_block.timestamp(),
                reservations: vec![],
            };
            return (state, Some(responder));
        }

        // this is an optimization, rejects proposal that exceeds lane limits OR
        // proposes a transaction in an unsupported lane
        if let Err(err) = Self::validate_transaction_lane_counts(
            proposed_block,
            &chainspec.transaction_config,
            &chainspec.evm_config,
        ) {
            let state = BlockValidationState::Invalid {
                timestamp: proposed_block.timestamp(),
                error: err,
            };
            return (state, Some(responder));
        }

        let proposed_gas_price = proposed_block.value().current_gas_price();
        if current_gas_price != proposed_gas_price {
            let state = BlockValidationState::Invalid {
                timestamp: proposed_block.timestamp(),
                error: Box::new(InvalidProposalError::InvalidGasPrice {
                    proposed_gas_price,
                    current_gas_price,
                }),
            };
            return (state, Some(responder));
        }

        let mut missing_transactions = HashMap::new();
        let mut canonical_expiration_count = 0;

        for (transaction_hash, approvals) in proposed_block.all_transactions() {
            let approvals_hash = match ApprovalsHash::compute(approvals) {
                Ok(approvals_hash) => approvals_hash,
                Err(error) => {
                    warn!(%transaction_hash, %error, "could not compute approvals hash");
                    let state = BlockValidationState::Invalid {
                        timestamp: proposed_block.timestamp(),
                        error: Box::new(InvalidProposalError::InvalidApprovalsHash(format!(
                            "{}",
                            error
                        ))),
                    };
                    return (state, Some(responder));
                }
            };
            // A transaction with a subjective expiration carries no timestamp or TTL in its signed
            // payload, so the proposal must include it with the ones it is validated, and then
            // executed, with.
            let maybe_canonical_expiration = proposed_block
                .value()
                .canonical_expiration(transaction_hash);
            match (
                has_subjective_expiration(transaction_hash),
                maybe_canonical_expiration,
            ) {
                (true, Some((timestamp, ttl))) => {
                    // Checked up front, so that an invalid timestamp is never recorded for a
                    // transaction this node learns about from the proposal.
                    if let Err(error) = validate_canonical_expiration(
                        transaction_hash,
                        timestamp,
                        ttl,
                        proposed_block.timestamp(),
                        chainspec,
                    ) {
                        warn!(
                            %transaction_hash, %error,
                            "transaction proposed with invalid subjective timestamp or TTL"
                        );
                        let state = BlockValidationState::Invalid {
                            timestamp: proposed_block.timestamp(),
                            error: error.into(),
                        };
                        return (state, Some(responder));
                    }
                    canonical_expiration_count += 1;
                }
                (true, None) => {
                    warn!(
                        %transaction_hash,
                        "transaction with a subjective expiration proposed without timestamp and \
                        TTL"
                    );
                    let state = BlockValidationState::Invalid {
                        timestamp: proposed_block.timestamp(),
                        error: Box::new(InvalidProposalError::MissingCanonicalExpiration {
                            transaction_hash: *transaction_hash,
                        }),
                    };
                    return (state, Some(responder));
                }
                // A transaction that can't have subjective expiration must have no entry; one
                // which does (like an entry for a transaction not in the proposal) isn't counted,
                // so it is caught as unexpected by the count check below.
                (false, _) => (),
            }
            let approval_info = ApprovalInfo::new(
                approvals.clone(),
                TransactionId::new(*transaction_hash, approvals_hash),
                maybe_canonical_expiration,
            );

            // this checks to see if the same transaction has been included multiple
            // times with different approvals, which is invalid
            if missing_transactions
                .insert(*transaction_hash, approval_info)
                .is_some()
            {
                warn!(%transaction_hash, "duplicated transaction in proposed block");
                let state = BlockValidationState::Invalid {
                    timestamp: proposed_block.timestamp(),
                    error: Box::new(InvalidProposalError::CompetingApprovals {
                        transaction_hash: *transaction_hash,
                    }),
                };
                return (state, Some(responder));
            }
        }

        // Every subjective expiration must belong to a transaction in the proposal which has one;
        // duplicated transactions have already been rejected above.
        if canonical_expiration_count != proposed_block.value().canonical_expirations().len() {
            warn!("proposed block has canonical expirations for transactions it does not include");
            let state = BlockValidationState::Invalid {
                timestamp: proposed_block.timestamp(),
                error: Box::new(InvalidProposalError::UnexpectedCanonicalExpirations),
            };
            return (state, Some(responder));
        }

        let state = BlockValidationState::InProgress {
            appendable_block: AppendableBlock::new(
                chainspec.transaction_config.clone(),
                chainspec.evm_config.clone(),
                current_gas_price,
                proposed_block.timestamp(),
            ),
            missing_transactions,
            missing_signatures,
            holders: iter::once((sender, HolderState::Unasked)).collect(),
            reserving_transactions: proposed_block
                .value()
                .all_transaction_hashes()
                .filter(may_reserve)
                .collect(),
            reservations: HashMap::new(),
            responders: vec![responder],
        };

        (state, None)
    }

    fn validate_transaction_lane_counts(
        block: &ProposedBlock<ClContext>,
        config: &TransactionConfig,
        evm_config: &EvmConfig,
    ) -> Result<(), Box<InvalidProposalError>> {
        let mut lanes = config.transaction_v1_config.get_supported_lanes();
        lanes.extend(evm_config.get_supported_lanes());
        if block.value().has_transaction_in_unsupported_lane(&lanes) {
            return Err(Box::new(InvalidProposalError::UnsupportedLane));
        }
        for supported_lane in lanes {
            let transactions = block.value().count(Some(supported_lane));
            let lane_count_limit = if evm_config.is_supported(supported_lane) {
                evm_config.get_max_transaction_count(supported_lane)
            } else {
                config
                    .transaction_v1_config
                    .get_max_transaction_count(supported_lane)
            };
            if lane_count_limit < transactions as u64 {
                warn!(
                    supported_lane,
                    lane_count_limit, transactions, "too many transactions in lane"
                );
                return Err(Box::new(InvalidProposalError::ExceedsLaneLimit {
                    lane_id: supported_lane,
                }));
            }
        }

        Ok(())
    }

    /// Adds the given responder to the collection if the current state is `InProgress` and returns
    /// `Added`.
    ///
    /// If the state is not `InProgress`, `ValidationCompleted` is returned with the responder and
    /// the value which should be provided to the responder.
    pub(super) fn add_responder(
        &mut self,
        responder: Responder<BlockValidationResult>,
    ) -> AddResponderResult {
        match self {
            BlockValidationState::InProgress { responders, .. } => {
                responders.push(responder);
                AddResponderResult::Added
            }
            BlockValidationState::Valid { reservations, .. } => {
                AddResponderResult::ValidationCompleted {
                    responder,
                    response_to_send: Ok(reservations.clone()),
                }
            }
            BlockValidationState::Invalid { error, .. } => {
                AddResponderResult::ValidationCompleted {
                    responder,
                    response_to_send: Err(error.clone()),
                }
            }
        }
    }

    /// If the current state is `InProgress` and the peer isn't already known, adds the peer.
    /// Otherwise, any existing entry is not updated and `false` is returned.
    pub(super) fn add_holder(&mut self, holder: NodeId) {
        match self {
            BlockValidationState::InProgress {
                appendable_block,
                holders,
                ..
            } => match holders.entry(holder) {
                Entry::Occupied(entry) => {
                    debug!(
                        block_timestamp = %appendable_block.timestamp(),
                        peer = %entry.key(),
                        "already registered peer as holder for block validation"
                    );
                }
                Entry::Vacant(entry) => {
                    entry.insert(HolderState::Unasked);
                }
            },
            BlockValidationState::Valid { .. } | BlockValidationState::Invalid { .. } => {
                warn!(state = %self, "unexpected state when adding holder");
            }
        }
    }

    /// If the current state is `InProgress` and the holder is present, sets the holder's state to
    /// `Failed`.
    pub(super) fn try_mark_holder_failed(&mut self, holder: &NodeId) {
        if let BlockValidationState::InProgress { holders, .. } = self {
            if let Some(holder_state) = holders.get_mut(holder) {
                debug_assert!(*holder_state != HolderState::Unasked);
                *holder_state = HolderState::Failed;
            }
        }
    }

    /// Returns fetch info based on the current state:
    ///   * if `InProgress` and there are no holders `Asked` (i.e. no ongoing fetches) and at least
    ///     one `Unasked` holder, returns `Start`
    ///   * if `InProgress` and any holder `Asked`, returns `Ongoing`
    ///   * if `InProgress` and all holders `Failed`, returns `Unable`
    ///   * if `Valid` or `Invalid`, returns `ValidationSucceeded` or `ValidationFailed`
    ///     respectively
    pub(super) fn start_fetching(&mut self) -> MaybeStartFetching {
        match self {
            BlockValidationState::InProgress {
                missing_transactions,
                missing_signatures,
                holders,
                ..
            } => {
                if missing_transactions.is_empty() && missing_signatures.is_empty() {
                    error!(
                        "should always have missing transactions or signatures while in state \
                        `InProgress`"
                    );
                    debug_assert!(false, "invalid state");
                    return MaybeStartFetching::ValidationFailed;
                }
                let mut unasked = None;
                for (peer_id, holder_state) in holders.iter() {
                    match holder_state {
                        HolderState::Unasked => {
                            unasked = Some(*peer_id);
                        }
                        HolderState::Asked => return MaybeStartFetching::Ongoing,
                        HolderState::Failed => {}
                    }
                }

                let holder = match unasked {
                    Some(peer) => peer,
                    None => return MaybeStartFetching::Unable,
                };
                // Mark the holder as `Asked`.  Safe to `expect` as we just found the entry above.
                *holders.get_mut(&holder).expect("must be in set") = HolderState::Asked;
                let missing_transactions = missing_transactions
                    .iter()
                    .map(|(dt_hash, info)| {
                        let missing_transaction = MissingTransaction {
                            transaction_id: info.transaction_id,
                            subjective_expiration_data: info.subjective_expiration_data,
                        };
                        (*dt_hash, missing_transaction)
                    })
                    .collect();
                let missing_signatures = missing_signatures.clone();
                MaybeStartFetching::Start {
                    holder,
                    missing_transactions,
                    missing_signatures,
                }
            }
            BlockValidationState::Valid { .. } => MaybeStartFetching::ValidationSucceeded,
            BlockValidationState::Invalid { .. } => MaybeStartFetching::ValidationFailed,
        }
    }

    pub(super) fn take_responders(&mut self) -> Vec<Responder<BlockValidationResult>> {
        match self {
            BlockValidationState::InProgress { responders, .. } => mem::take(responders),
            BlockValidationState::Valid { .. } | BlockValidationState::Invalid { .. } => vec![],
        }
    }

    /// If the current state is `InProgress` and `dt_hash` is present, tries to add the footprint to
    /// the appendable block to continue validation of the proposed block.
    pub(super) fn try_add_transaction_footprint(
        &mut self,
        transaction_hash: &TransactionHash,
        footprint: &TransactionFootprint,
    ) -> Vec<Responder<BlockValidationResult>> {
        let (new_state, responders) = match self {
            BlockValidationState::InProgress {
                appendable_block,
                missing_transactions,
                missing_signatures,
                reserving_transactions,
                reservations,
                responders,
                ..
            } => {
                let approvals_info = match missing_transactions.remove(transaction_hash) {
                    Some(info) => info,
                    None => {
                        // If this transaction is not present, just return.
                        return vec![];
                    }
                };
                // Try adding the footprint to the appendable block to see if the block remains
                // valid.
                // The fetched transaction may differ from the proposed one in its approvals.
                // Validate the proposed approvals.
                let ApprovalInfo {
                    approvals,
                    transaction_id: _,
                    subjective_expiration_data,
                } = approvals_info;
                let mut footprint = footprint.clone().with_approvals(approvals);
                // A transaction with a subjective expiration carries no timestamp or TTL in its
                // signed payload: the footprint holds the ones this node records for it, and the
                // proposal the ones the proposer includes it with. The proposer's are validated
                // like those of any other transaction, and must make the transaction unexpired.
                // Additionally, this node only accepts the transaction if by its own record it
                // hasn't expired either.
                let mut maybe_own_expiry = None;
                if let Some((timestamp, ttl)) = subjective_expiration_data {
                    maybe_own_expiry = Some(footprint.timestamp().saturating_add(footprint.ttl()));
                    footprint = footprint.with_canonical_expiration(timestamp, ttl);
                }
                let block_timestamp = appendable_block.timestamp();
                match appendable_block.add_transaction(&footprint) {
                    Ok(_)
                        if maybe_own_expiry
                            .is_some_and(|own_expiry| own_expiry < block_timestamp) =>
                    {
                        let own_expiry = maybe_own_expiry.unwrap_or(block_timestamp);
                        info!(
                            %transaction_hash,
                            %own_expiry,
                            %block_timestamp,
                            "block invalid: transaction expired by this node's own record"
                        );
                        // There is a chance that a peer recorded the transaction after we did so for that peer the
                        // transaction is still not expired. If the transaction is expired "slightly" we treat it
                        // as a transaction propagation issue and don't ban for that (although we still won't vote
                        // on the proposal. If a peer tries to offer us a txn that is "very" expired - that's a
                        // bannable offence
                        let error = if own_expiry.saturating_add(SUBJECTIVE_EXPIRY_GRACE_PERIOD)
                            < block_timestamp
                        {
                            InvalidProposalError::ExpiredTransactionBeyondGracePeriod {
                                transaction_hash: *transaction_hash,
                                expired_at: own_expiry,
                            }
                        } else {
                            InvalidProposalError::SubjectivelyExpiredTransaction {
                                transaction_hash: *transaction_hash,
                                expired_at: own_expiry,
                            }
                        };
                        let new_state = BlockValidationState::Invalid {
                            timestamp: block_timestamp,
                            error: Box::new(error),
                        };
                        (new_state, mem::take(responders))
                    }
                    Ok(_) => {
                        // Kept for checking the proposal against the transactions in flight and
                        // the accounts' nonces once it is otherwise valid.
                        let reservation = footprint.reservation();
                        let nonce_use = footprint.nonce_use();
                        if reservation.is_some() || nonce_use.is_some() {
                            reservations.insert(
                                *transaction_hash,
                                ProposedReservation {
                                    transaction_hash: *transaction_hash,
                                    reservation,
                                    nonce_use,
                                },
                            );
                        }
                        if !missing_transactions.is_empty() || !missing_signatures.is_empty() {
                            // The appendable block is still valid, but we still have missing
                            // transactions - nothing further to do here.
                            debug!(
                                block_timestamp = %appendable_block.timestamp(),
                                missing_transactions_len = missing_transactions.len(),
                                "still missing transactions - block validation incomplete"
                            );
                            return vec![];
                        }
                        debug!(
                            block_timestamp = %appendable_block.timestamp(),
                            "no further missing transactions - block validation complete"
                        );
                        let new_state = BlockValidationState::Valid {
                            timestamp: appendable_block.timestamp(),
                            reservations: in_block_order(reserving_transactions, reservations),
                        };
                        (new_state, mem::take(responders))
                    }
                    Err(error) => {
                        warn!(%transaction_hash, ?footprint, %error, "block invalid");
                        let new_state = BlockValidationState::Invalid {
                            timestamp: appendable_block.timestamp(),
                            error: error.into(),
                        };
                        (new_state, mem::take(responders))
                    }
                }
            }
            BlockValidationState::Valid { .. } | BlockValidationState::Invalid { .. } => {
                return vec![]
            }
        };
        *self = new_state;
        responders
    }

    /// If the current state is `InProgress` and `dt_hash` is present, tries to add the footprint to
    /// the appendable block to continue validation of the proposed block.
    pub(super) fn try_add_signature(
        &mut self,
        finality_signature_id: &FinalitySignatureId,
    ) -> Vec<Responder<BlockValidationResult>> {
        let (new_state, responders) = match self {
            BlockValidationState::InProgress {
                appendable_block,
                missing_transactions,
                missing_signatures,
                reserving_transactions,
                reservations,
                responders,
                ..
            } => {
                missing_signatures.remove(finality_signature_id);
                if missing_signatures.is_empty() && missing_transactions.is_empty() {
                    debug!(
                        block_timestamp = %appendable_block.timestamp(),
                        "no further missing transactions or signatures - block validation complete"
                    );
                    let new_state = BlockValidationState::Valid {
                        timestamp: appendable_block.timestamp(),
                        reservations: in_block_order(reserving_transactions, reservations),
                    };
                    (new_state, mem::take(responders))
                } else {
                    debug!(
                        block_timestamp = %appendable_block.timestamp(),
                        missing_transactions_len = missing_transactions.len(),
                        missing_signatures_len = missing_signatures.len(),
                        "still missing transactions or signatures - block validation incomplete"
                    );
                    return vec![];
                }
            }
            BlockValidationState::Valid { .. } | BlockValidationState::Invalid { .. } => {
                return vec![]
            }
        };
        *self = new_state;
        responders
    }

    /// If the current state is `InProgress` and `dt_hash` is present, sets the state to `Invalid`
    /// and returns the responders.
    pub(super) fn try_mark_invalid(
        &mut self,
        transaction_hash: &TransactionHash,
    ) -> Vec<Responder<BlockValidationResult>> {
        let (timestamp, responders) = match self {
            BlockValidationState::InProgress {
                appendable_block,
                missing_transactions,
                responders,
                ..
            } => {
                if !missing_transactions.contains_key(transaction_hash) {
                    return vec![];
                }
                (appendable_block.timestamp(), mem::take(responders))
            }
            BlockValidationState::Valid { .. } | BlockValidationState::Invalid { .. } => {
                return vec![]
            }
        };
        *self = BlockValidationState::Invalid {
            timestamp,
            error: Box::new(InvalidProposalError::UnfetchedTransaction {
                transaction_hash: *transaction_hash,
            }),
        };
        responders
    }

    /// If the current state is `InProgress` and `finality_signature_id` is present, sets the state
    /// to `Invalid` and returns the responders.
    pub(super) fn try_mark_invalid_signature(
        &mut self,
        finality_signature_id: &FinalitySignatureId,
    ) -> Vec<Responder<BlockValidationResult>> {
        let (timestamp, responders) = match self {
            BlockValidationState::InProgress {
                appendable_block,
                missing_signatures,
                responders,
                ..
            } => {
                if !missing_signatures.contains(finality_signature_id) {
                    return vec![];
                }
                (appendable_block.timestamp(), mem::take(responders))
            }
            BlockValidationState::Valid { .. } | BlockValidationState::Invalid { .. } => {
                return vec![]
            }
        };
        *self = BlockValidationState::Invalid {
            timestamp,
            error: Box::new(InvalidProposalError::InvalidFinalitySignature(
                finality_signature_id.clone(),
            )),
        };
        responders
    }

    pub(super) fn block_timestamp_if_completed(&self) -> Option<Timestamp> {
        match self {
            BlockValidationState::InProgress { .. } => None,
            BlockValidationState::Valid { timestamp, .. }
            | BlockValidationState::Invalid { timestamp, .. } => Some(*timestamp),
        }
    }

    #[cfg(test)]
    pub(super) fn missing_hashes(&self) -> Vec<TransactionHash> {
        match self {
            BlockValidationState::InProgress {
                missing_transactions,
                ..
            } => missing_transactions.keys().copied().collect(),
            BlockValidationState::Valid { .. } | BlockValidationState::Invalid { .. } => vec![],
        }
    }

    #[cfg(test)]
    pub(super) fn holders_mut(&mut self) -> Option<&mut HashMap<NodeId, HolderState>> {
        match self {
            BlockValidationState::InProgress { holders, .. } => Some(holders),
            BlockValidationState::Valid { .. } | BlockValidationState::Invalid { .. } => None,
        }
    }

    #[cfg(test)]
    pub(super) fn responder_count(&self) -> usize {
        match self {
            BlockValidationState::InProgress { responders, .. } => responders.len(),
            BlockValidationState::Valid { .. } | BlockValidationState::Invalid { .. } => 0,
        }
    }

    #[cfg(test)]
    pub(super) fn completed(&self) -> bool {
        !matches!(self, BlockValidationState::InProgress { .. })
    }
}

impl Display for BlockValidationState {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> fmt::Result {
        match self {
            BlockValidationState::InProgress {
                appendable_block,
                missing_transactions,
                missing_signatures,
                holders,
                responders,
                ..
            } => {
                write!(
                    formatter,
                    "BlockValidationState::InProgress({}, {} missing transactions, \
                    {} missing signatures, {} holders, {} responders)",
                    appendable_block,
                    missing_transactions.len(),
                    missing_signatures.len(),
                    holders.len(),
                    responders.len()
                )
            }
            BlockValidationState::Valid { timestamp, .. } => {
                write!(formatter, "BlockValidationState::Valid({timestamp})")
            }
            BlockValidationState::Invalid { timestamp, error } => {
                write!(
                    formatter,
                    "BlockValidationState::Invalid({timestamp} {:?})",
                    error
                )
            }
        }
    }
}

/// Checks the timestamp and TTL a block proposes a transaction with a subjective expiration with.
fn validate_canonical_expiration(
    transaction_hash: &TransactionHash,
    timestamp: Timestamp,
    ttl: TimeDiff,
    block_timestamp: Timestamp,
    chainspec: &Chainspec,
) -> Result<(), AddError> {
    let exceeds_subjective_ttl = subjective_ttl(&chainspec.evm_config, transaction_hash)
        .is_some_and(|max_ttl| ttl > max_ttl);
    if exceeds_subjective_ttl || ttl > chainspec.transaction_config.max_ttl {
        return Err(AddError::ExcessiveTtl);
    }
    if timestamp > block_timestamp {
        return Err(AddError::FutureDatedDeploy);
    }
    if timestamp.saturating_add(ttl) < block_timestamp {
        return Err(AddError::Expired);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use futures::channel::oneshot;
    use rand::Rng;

    use casper_types::{
        testing::TestRng, ChainspecRawBytes, TimeDiff, Transaction, TransactionHash, TransactionV1,
    };

    use super::{super::tests::*, *};
    use crate::utils::Loadable;

    struct Fixture<'a> {
        rng: &'a mut TestRng,
        transactions: Vec<Transaction>,
        chainspec: Chainspec,
    }

    impl<'a> Fixture<'a> {
        fn new(rng: &'a mut TestRng) -> Self {
            let (chainspec, _) = <(Chainspec, ChainspecRawBytes)>::from_resources("local");
            Fixture {
                rng,
                transactions: vec![],
                chainspec,
            }
        }

        fn new_with_block_gas_limit(rng: &'a mut TestRng, block_limit: u64) -> Self {
            let (mut chainspec, _) = <(Chainspec, ChainspecRawBytes)>::from_resources("local");
            chainspec.transaction_config.block_gas_limit = block_limit;
            Fixture {
                rng,
                transactions: vec![],
                chainspec,
            }
        }

        fn footprints(&self) -> Vec<(TransactionHash, TransactionFootprint)> {
            self.transactions
                .iter()
                .map(|transaction| {
                    (
                        transaction.hash(),
                        TransactionFootprint::new(&self.chainspec, transaction, None)
                            .expect("must create footprint"),
                    )
                })
                .collect()
        }

        fn new_state(
            &mut self,
            mint_count: u64,
            auction_count: u64,
            install_upgrade_count: u64,
            standard_count: u64,
        ) -> (BlockValidationState, MaybeBlockValidationStateResponder) {
            let total_non_transfer_count = standard_count + auction_count + install_upgrade_count;
            let ttl = TimeDiff::from_seconds(10);
            let timestamp = Timestamp::from(1000 + total_non_transfer_count + mint_count);

            let mint_for_block = {
                let mut ret = vec![];
                for _ in 0..mint_count {
                    let txn = new_mint(self.rng, timestamp, ttl);
                    ret.push((txn.hash(), txn.approvals().clone()));
                    self.transactions.push(txn);
                }

                ret
            };

            let auction_for_block = {
                let mut ret = vec![];
                for _ in 0..auction_count {
                    let txn = new_auction(self.rng, timestamp, ttl);
                    ret.push((txn.hash(), txn.approvals().clone()));
                    self.transactions.push(txn);
                }
                ret
            };

            let install_upgrade_for_block = {
                let mut ret = vec![];
                for _ in 0..install_upgrade_count {
                    let txn: Transaction =
                        TransactionV1::random_install_upgrade(self.rng, Some(timestamp), Some(ttl))
                            .into();
                    ret.push((txn.hash(), txn.approvals().clone()));
                    self.transactions.push(txn);
                }
                ret
            };

            let standard_for_block = {
                let mut ret = vec![];
                for _ in 0..standard_count {
                    let txn = new_standard(self.rng, timestamp, ttl);
                    ret.push((txn.hash(), txn.approvals().clone()));
                    self.transactions.push(txn);
                }
                ret
            };

            let proposed_block = new_proposed_block(
                timestamp,
                mint_for_block,
                auction_for_block,
                install_upgrade_for_block,
                standard_for_block,
            );

            BlockValidationState::new(
                &proposed_block,
                HashSet::new(),
                NodeId::random(self.rng),
                new_responder(),
                1u8,
                &self.chainspec,
            )
        }
    }

    fn new_responder() -> Responder<BlockValidationResult> {
        let (sender, _receiver) = oneshot::channel();
        Responder::without_shutdown(sender)
    }

    // Please note: values in the following test cases must match the production chainspec.
    const MAX_LARGE_COUNT: u64 = 1;
    const MAX_AUCTION_COUNT: u64 = 650;
    const MAX_INSTALL_UPGRADE_COUNT: u64 = 1;
    const MAX_MINT_COUNT: u64 = 650;

    #[derive(Debug)]
    struct TestCase {
        mint_count: u64,
        auction_count: u64,
        install_upgrade_count: u64,
        standard_count: u64,
        state_validator: fn((BlockValidationState, MaybeBlockValidationStateResponder)) -> bool,
    }

    const NO_TRANSACTIONS: TestCase = TestCase {
        mint_count: 0,
        auction_count: 0,
        install_upgrade_count: 0,
        standard_count: 0,
        state_validator: |(state, responder)| {
            responder.is_some() && matches!(state, BlockValidationState::Valid { .. })
        },
    };

    const FULL_AUCTION: TestCase = TestCase {
        mint_count: 0,
        auction_count: MAX_AUCTION_COUNT,
        install_upgrade_count: 0,
        standard_count: 0,
        state_validator: |(state, responder)| {
            responder.is_none() && matches!(state, BlockValidationState::InProgress { .. })
        },
    };

    const LESS_THAN_MAX_AUCTION: TestCase = TestCase {
        auction_count: FULL_AUCTION.auction_count - 1,
        state_validator: |(state, responder)| {
            responder.is_none() && matches!(state, BlockValidationState::InProgress { .. })
        },
        ..FULL_AUCTION
    };

    const TOO_MANY_AUCTION: TestCase = TestCase {
        auction_count: FULL_AUCTION.auction_count + 1,
        state_validator: |(state, responder)| {
            responder.is_some() && matches!(state, BlockValidationState::Invalid { .. })
        },
        ..FULL_AUCTION
    };

    const FULL_INSTALL_UPGRADE: TestCase = TestCase {
        mint_count: 0,
        auction_count: 0,
        install_upgrade_count: MAX_INSTALL_UPGRADE_COUNT,
        standard_count: 0,
        state_validator: |(state, responder)| {
            responder.is_none() && matches!(state, BlockValidationState::InProgress { .. })
        },
    };

    #[allow(dead_code)]
    const LESS_THAN_MAX_INSTALL_UPGRADE: TestCase = TestCase {
        install_upgrade_count: FULL_INSTALL_UPGRADE.install_upgrade_count - 1,
        state_validator: |(state, responder)| {
            responder.is_none() && matches!(state, BlockValidationState::InProgress { .. })
        },
        ..FULL_INSTALL_UPGRADE
    };

    const TOO_MANY_INSTALL_UPGRADE: TestCase = TestCase {
        install_upgrade_count: FULL_INSTALL_UPGRADE.install_upgrade_count + 1,
        state_validator: |(state, responder)| {
            responder.is_some() && matches!(state, BlockValidationState::Invalid { .. })
        },
        ..FULL_INSTALL_UPGRADE
    };

    const FULL_STANDARD: TestCase = TestCase {
        mint_count: 0,
        auction_count: 0,
        install_upgrade_count: 0,
        standard_count: MAX_LARGE_COUNT,
        state_validator: |(state, responder)| {
            responder.is_none() && matches!(state, BlockValidationState::InProgress { .. })
        },
    };

    // const LESS_THAN_MAX_STANDARD: TestCase = TestCase {
    //     standard_count: FULL_STANDARD.standard_count - 1,
    //     state_validator: |(state, responder)| {
    //         responder.is_none() && matches!(state, BlockValidationState::InProgress { .. })
    //     },
    //     ..FULL_STANDARD
    // };

    const TOO_MANY_STANDARD: TestCase = TestCase {
        standard_count: FULL_STANDARD.standard_count + 1,
        state_validator: |(state, responder)| {
            responder.is_some() && matches!(state, BlockValidationState::Invalid { .. })
        },
        ..FULL_STANDARD
    };

    const FULL_MINT: TestCase = TestCase {
        mint_count: MAX_MINT_COUNT,
        auction_count: 0,
        install_upgrade_count: 0,
        standard_count: 0,
        state_validator: |(state, responder)| {
            responder.is_none() && matches!(state, BlockValidationState::InProgress { .. })
        },
    };

    const LESS_THAN_MAX_MINT: TestCase = TestCase {
        mint_count: FULL_MINT.mint_count - 1,
        state_validator: |(state, responder)| {
            responder.is_none() && matches!(state, BlockValidationState::InProgress { .. })
        },
        ..FULL_MINT
    };

    const TOO_MANY_MINT: TestCase = TestCase {
        mint_count: FULL_MINT.mint_count + 1,
        state_validator: |(state, responder)| {
            responder.is_some() && matches!(state, BlockValidationState::Invalid { .. })
        },
        ..FULL_MINT
    };

    fn run_test_case(
        TestCase {
            mint_count,
            auction_count,
            install_upgrade_count,
            standard_count,
            state_validator,
        }: TestCase,
        rng: &mut TestRng,
    ) {
        let mut fixture = Fixture::new(rng);
        let state = fixture.new_state(
            mint_count,
            auction_count,
            install_upgrade_count,
            standard_count,
        );
        assert!(state_validator(state));
    }

    #[test]
    fn new_state_should_be_valid_with_no_transactions() {
        let mut rng = TestRng::new();
        run_test_case(NO_TRANSACTIONS, &mut rng);
    }

    #[test]
    fn new_state_should_respect_auction_limits() {
        let mut rng = TestRng::new();
        run_test_case(TOO_MANY_AUCTION, &mut rng);
        run_test_case(FULL_AUCTION, &mut rng);
        run_test_case(LESS_THAN_MAX_AUCTION, &mut rng);
    }

    #[test]
    fn new_state_should_respect_install_upgrade_limits() {
        let mut rng = TestRng::new();
        run_test_case(TOO_MANY_INSTALL_UPGRADE, &mut rng);
        run_test_case(FULL_INSTALL_UPGRADE, &mut rng);
        //TODO: Fix test setup so this isn't identical to the no transactions case
        //run_test_case(LESS_THAN_MAX_INSTALL_UPGRADE, &mut rng);
    }

    #[test]
    fn new_state_should_respect_standard_limits() {
        let mut rng = TestRng::new();
        run_test_case(TOO_MANY_STANDARD, &mut rng);
        run_test_case(FULL_STANDARD, &mut rng);
        // NOTE: current prod chainspec has a limit of 1 large transaction, so one less is 0 which
        // makes the test invalid run_test_case(LESS_THAN_MAX_STANDARD, &mut rng);
    }

    #[test]
    fn new_state_should_respect_mint_limits() {
        let mut rng = TestRng::new();
        run_test_case(TOO_MANY_MINT, &mut rng);
        run_test_case(FULL_MINT, &mut rng);
        run_test_case(LESS_THAN_MAX_MINT, &mut rng);
    }

    #[test]
    fn new_state_should_be_invalid_with_duplicated_transaction() {
        let mut rng = TestRng::new();
        let fixture = Fixture::new(&mut rng);

        let timestamp = Timestamp::from(1000);
        let mint = vec![new_mint(fixture.rng, timestamp, TimeDiff::from_millis(200)); 2];

        let mint_for_block: Vec<(TransactionHash, BTreeSet<Approval>)> = mint
            .iter()
            .map(|transaction| (transaction.hash(), transaction.approvals()))
            .collect();

        let proposed_block = new_proposed_block(timestamp, mint_for_block, vec![], vec![], vec![]);

        let (state, maybe_responder) = BlockValidationState::new(
            &proposed_block,
            HashSet::new(),
            NodeId::random(fixture.rng),
            new_responder(),
            1u8,
            &fixture.chainspec,
        );

        assert!(matches!(state, BlockValidationState::Invalid { .. }));
        assert!(maybe_responder.is_some());
    }

    #[test]
    fn new_state_should_be_in_progress_with_some_transactions() {
        let mut rng = TestRng::new();
        let mut fixture = Fixture::new(&mut rng);

        // This test must generate number of transactions within the limits as per the chainspec.
        let (transfer_count, auction_count, install_upgrade_count, standard_count) = loop {
            let transfer_count = fixture.rng.gen_range(0..10);
            let auction_count = fixture.rng.gen_range(0..20);
            let install_upgrade_count = fixture.rng.gen_range(0..2);
            let standard_count = fixture.rng.gen_range(0..2);
            // Ensure at least one transaction is generated. Otherwise, the state will be Valid.
            if transfer_count + auction_count + install_upgrade_count + standard_count > 0 {
                break (
                    transfer_count,
                    auction_count,
                    install_upgrade_count,
                    standard_count,
                );
            }
        };
        let (state, maybe_responder) = fixture.new_state(
            transfer_count,
            auction_count,
            install_upgrade_count,
            standard_count,
        );

        match state {
            BlockValidationState::InProgress {
                missing_transactions,
                holders,
                responders,
                ..
            } => {
                assert_eq!(
                    missing_transactions.len() as u64,
                    standard_count + transfer_count + install_upgrade_count + auction_count
                );
                assert_eq!(holders.len(), 1);
                assert_eq!(holders.values().next().unwrap(), &HolderState::Unasked);
                assert_eq!(responders.len(), 1);
            }
            BlockValidationState::Valid { .. } | BlockValidationState::Invalid { .. } => {
                panic!("unexpected state")
            }
        }
        assert!(maybe_responder.is_none());
    }

    #[test]
    fn should_add_responder_if_in_progress() {
        let mut rng = TestRng::new();
        let mut fixture = Fixture::new(&mut rng);
        let (mut state, _maybe_responder) = fixture.new_state(2, 2, 1, 1);
        assert!(matches!(state, BlockValidationState::InProgress { .. }));
        assert_eq!(state.responder_count(), 1);

        let add_responder_result = state.add_responder(new_responder());
        assert!(matches!(add_responder_result, AddResponderResult::Added));
        assert_eq!(state.responder_count(), 2);
    }

    #[test]
    fn should_not_add_responder_if_valid() {
        let mut state = BlockValidationState::Valid {
            timestamp: Timestamp::from(1000),
            reservations: vec![],
        };
        let add_responder_result = state.add_responder(new_responder());
        assert!(matches!(
            add_responder_result,
            AddResponderResult::ValidationCompleted {
                response_to_send: Ok(_),
                ..
            }
        ));
        assert_eq!(state.responder_count(), 0);
    }

    #[test]
    fn should_not_add_responder_if_invalid() {
        let err = InvalidProposalError::InvalidTransaction(
            "should_not_add_responder_if_invalid".to_string(),
        );
        let mut state = BlockValidationState::Invalid {
            timestamp: Timestamp::from(1000),
            error: Box::new(err),
        };
        let add_responder_result = state.add_responder(new_responder());
        assert!(matches!(
            add_responder_result,
            AddResponderResult::ValidationCompleted {
                response_to_send: Err(_err),
                ..
            }
        ));
        assert_eq!(state.responder_count(), 0);
    }

    #[test]
    fn should_add_new_holder_if_in_progress() {
        let mut rng = TestRng::new();
        let mut fixture = Fixture::new(&mut rng);
        let (mut state, _maybe_responder) = fixture.new_state(2, 2, 1, 1);
        assert!(matches!(state, BlockValidationState::InProgress { .. }));
        assert_eq!(state.holders_mut().unwrap().len(), 1);

        let new_holder = NodeId::random(fixture.rng);
        state.add_holder(new_holder);
        assert_eq!(state.holders_mut().unwrap().len(), 2);
        assert_eq!(
            state.holders_mut().unwrap().get(&new_holder),
            Some(&HolderState::Unasked)
        );
    }

    #[test]
    fn should_not_change_holder_state() {
        let mut rng = TestRng::new();
        let mut fixture = Fixture::new(&mut rng);
        let (mut state, _maybe_responder) = fixture.new_state(2, 2, 1, 1);
        assert!(matches!(state, BlockValidationState::InProgress { .. }));
        let (holder, holder_state) = state
            .holders_mut()
            .expect("should have holders")
            .iter_mut()
            .next()
            .expect("should have one entry");
        *holder_state = HolderState::Asked;
        let holder = *holder;

        state.add_holder(holder);
        assert_eq!(state.holders_mut().unwrap().len(), 1);
        assert_eq!(
            state.holders_mut().unwrap().get(&holder),
            Some(&HolderState::Asked)
        );
    }

    #[test]
    fn should_start_fetching() {
        let mut rng = TestRng::new();
        let mut fixture = Fixture::new(&mut rng);
        let (mut state, _maybe_responder) = fixture.new_state(2, 2, 1, 1);
        assert!(matches!(state, BlockValidationState::InProgress { .. }));
        let (holder, holder_state) = state
            .holders_mut()
            .expect("should have holders")
            .iter_mut()
            .next()
            .expect("should have one entry");
        assert_eq!(*holder_state, HolderState::Unasked);
        let original_holder = *holder;

        // We currently have one unasked holder.  Add some failed holders - should still return
        // `MaybeStartFetching::Start` containing the original holder.
        for _ in 0..3 {
            state
                .holders_mut()
                .unwrap()
                .insert(NodeId::random(fixture.rng), HolderState::Failed);
        }

        let maybe_start_fetching = state.start_fetching();
        match maybe_start_fetching {
            MaybeStartFetching::Start {
                holder,
                missing_transactions,
                ..
            } => {
                assert_eq!(holder, original_holder);
                assert_eq!(missing_transactions.len(), 6);
            }
            _ => panic!("unexpected return value"),
        }

        // The original holder should now be marked as `Asked`.
        let holder_state = state.holders_mut().unwrap().get(&original_holder);
        assert_eq!(holder_state, Some(&HolderState::Asked));
    }

    #[test]
    fn start_fetching_should_return_ongoing_if_any_holder_in_asked_state() {
        let mut rng = TestRng::new();
        let mut fixture = Fixture::new(&mut rng);
        let (mut state, _maybe_responder) = fixture.new_state(2, 2, 1, 1);
        assert!(matches!(state, BlockValidationState::InProgress { .. }));

        // Change the current (only) holder's state to `Asked`.
        let maybe_start_fetching = state.start_fetching();
        assert!(matches!(
            maybe_start_fetching,
            MaybeStartFetching::Start { .. }
        ));
        let holder_state = state.holders_mut().unwrap().values().next();
        assert_eq!(holder_state, Some(&HolderState::Asked));

        // Add some unasked holders and some failed - should still return
        // `MaybeStartFetching::Ongoing`.
        let unasked_count = fixture.rng.gen_range(0..3);
        for _ in 0..unasked_count {
            state
                .holders_mut()
                .unwrap()
                .insert(NodeId::random(fixture.rng), HolderState::Unasked);
        }
        let failed_count = fixture.rng.gen_range(0..3);
        for _ in 0..failed_count {
            state
                .holders_mut()
                .unwrap()
                .insert(NodeId::random(fixture.rng), HolderState::Failed);
        }

        // Clone the holders collection before calling `start_fetching` as it should be unmodified
        // by the call.
        let holders_before = state.holders_mut().unwrap().clone();

        // `start_fetching` should return `Ongoing` due to the single `Asked` holder.
        let maybe_start_fetching = state.start_fetching();
        assert_eq!(maybe_start_fetching, MaybeStartFetching::Ongoing);

        // The holders should be unchanged.
        assert_eq!(state.holders_mut().unwrap(), &holders_before);
    }

    #[test]
    fn start_fetching_should_return_unable_if_all_holders_in_failed_state() {
        let mut rng = TestRng::new();
        let mut fixture = Fixture::new(&mut rng);
        let (mut state, _maybe_responder) = fixture.new_state(2, 2, 1, 1);
        assert!(matches!(state, BlockValidationState::InProgress { .. }));

        // Set the original holder's state to `Failed` and add some more failed.
        *state
            .holders_mut()
            .expect("should have holders")
            .values_mut()
            .next()
            .expect("should have one entry") = HolderState::Failed;

        let failed_count = fixture.rng.gen_range(0..3);
        for _ in 0..failed_count {
            state
                .holders_mut()
                .unwrap()
                .insert(NodeId::random(fixture.rng), HolderState::Failed);
        }

        // Clone the holders collection before calling `start_fetching` as it should be unmodified
        // by the call.
        let holders_before = state.holders_mut().unwrap().clone();

        // `start_fetching` should return `Unable` due to no un-failed holders.
        let maybe_start_fetching = state.start_fetching();
        assert_eq!(maybe_start_fetching, MaybeStartFetching::Unable);

        // The holders should be unchanged.
        assert_eq!(state.holders_mut().unwrap(), &holders_before);
    }

    #[test]
    fn start_fetching_should_return_validation_succeeded_if_valid() {
        let mut state = BlockValidationState::Valid {
            timestamp: Timestamp::from(1000),
            reservations: vec![],
        };
        let maybe_start_fetching = state.start_fetching();
        assert_eq!(
            maybe_start_fetching,
            MaybeStartFetching::ValidationSucceeded
        );
    }

    #[test]
    fn start_fetching_should_return_validation_failed_if_invalid() {
        let mut state = BlockValidationState::Invalid {
            timestamp: Timestamp::from(1000),
            error: Box::new(InvalidProposalError::InvalidTransaction(
                "start_fetching_should_return_validation_failed_if_invalid".to_string(),
            )),
        };
        let maybe_start_fetching = state.start_fetching();
        assert_eq!(maybe_start_fetching, MaybeStartFetching::ValidationFailed);
    }

    #[test]
    fn state_should_change_to_validation_succeeded() {
        let mut rng = TestRng::new();
        let mut fixture = Fixture::new_with_block_gas_limit(&mut rng, 50_000_000_000_000);
        let (mut state, _maybe_responder) = fixture.new_state(2, 2, 1, 1);
        assert!(matches!(state, BlockValidationState::InProgress { .. }));

        // While there is still at least one missing transaction, `try_add_transaction_footprint`
        // should keep the state `InProgress` and never return responders.
        let mut footprints = fixture.footprints();
        while footprints.len() > 1 {
            let (transaction_hash, footprint) = footprints.pop().unwrap();
            let responders = state.try_add_transaction_footprint(&transaction_hash, &footprint);
            assert!(responders.is_empty());
            assert!(matches!(
                state,
                BlockValidationState::InProgress { ref responders, .. }
                if !responders.is_empty()
            ));
        }

        // The final transaction should cause the state to go to `Valid` and the responders to be
        // returned.
        let (dt_hash, footprint) = footprints.pop().unwrap();
        let responders = state.try_add_transaction_footprint(&dt_hash, &footprint);
        assert_eq!(responders.len(), 1);
        assert!(matches!(state, BlockValidationState::Valid { .. }));
    }

    #[test]
    fn unrelated_transaction_added_should_not_change_state() {
        let mut rng = TestRng::new();
        let mut fixture = Fixture::new(&mut rng);
        let (mut state, _maybe_responder) = fixture.new_state(2, 2, 1, 1);
        let (appendable_block_before, missing_transactions_before, holders_before) = match &state {
            BlockValidationState::InProgress {
                appendable_block,
                missing_transactions,
                holders,
                ..
            } => (
                appendable_block.clone(),
                missing_transactions.clone(),
                holders.clone(),
            ),
            BlockValidationState::Valid { .. } | BlockValidationState::Invalid { .. } => {
                panic!("unexpected state")
            }
        };

        // Create a new, random transaction.
        let transaction = new_standard(fixture.rng, 1500.into(), TimeDiff::from_seconds(1));
        let transaction_hash = transaction.hash();
        let chainspec = Chainspec::default();
        let footprint = TransactionFootprint::new(&chainspec, &transaction, None).unwrap();

        // Ensure trying to add it doesn't change the state.
        let responders = state.try_add_transaction_footprint(&transaction_hash, &footprint);
        assert!(responders.is_empty());
        match &state {
            BlockValidationState::InProgress {
                appendable_block,
                missing_transactions: missing_deploys,
                holders,
                ..
            } => {
                assert_eq!(&appendable_block_before, appendable_block);
                assert_eq!(&missing_transactions_before, missing_deploys);
                assert_eq!(&holders_before, holders);
            }
            BlockValidationState::Valid { .. } | BlockValidationState::Invalid { .. } => {
                panic!("unexpected state")
            }
        };
    }

    #[test]
    fn state_should_change_to_validation_failed() {
        let mut rng = TestRng::new();
        let mut fixture = Fixture::new(&mut rng);
        // Add an invalid (future-dated) transaction to the fixture.
        let invalid_transaction =
            new_standard(fixture.rng, Timestamp::MAX, TimeDiff::from_seconds(1));
        let invalid_transaction_hash = invalid_transaction.hash();
        fixture.transactions.push(invalid_transaction.clone());
        let (mut state, _maybe_responder) = fixture.new_state(1, 1, 1, 1);
        assert!(matches!(state, BlockValidationState::InProgress { .. }));
        if let BlockValidationState::InProgress {
            ref mut missing_transactions,
            ..
        } = state
        {
            let approvals = invalid_transaction.approvals();
            let info = ApprovalInfo::new(approvals, invalid_transaction.compute_id(), None);
            missing_transactions.insert(invalid_transaction_hash, info);
        };

        // Add some valid deploys, should keep the state `InProgress` and never return responders.
        let mut footprints = fixture.footprints();
        while footprints.len() > 3 {
            let (dt_hash, footprint) = footprints.pop().unwrap();
            if dt_hash == invalid_transaction_hash {
                continue;
            }
            let responders = state.try_add_transaction_footprint(&dt_hash, &footprint);
            assert!(responders.is_empty());
        }

        let transaction_hash = invalid_transaction.hash();
        // The invalid transaction should cause the state to go to `Invalid` and the responders to
        // be returned.
        let chainspec = Chainspec::default();
        let footprint = TransactionFootprint::new(&chainspec, &invalid_transaction, None).unwrap();
        let responders = state.try_add_transaction_footprint(&transaction_hash, &footprint);
        assert_eq!(responders.len(), 1);
        assert!(matches!(state, BlockValidationState::Invalid { .. }));
    }
}
