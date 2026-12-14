use std::{collections::BTreeSet, fmt};

use datasize::DataSize;
use serde::{Deserialize, Serialize};

use casper_types::Timestamp;

use crate::components::consensus::{
    consensus_protocol::ProposedBlock, protocols::zug::RoundId, traits::Context,
    utils::ValidatorIndex,
};

/// A proposal in the consensus protocol.
#[derive(Clone, Hash, Serialize, Deserialize, Debug, PartialEq, Eq, DataSize)]
#[serde(bound(
    serialize = "C::Hash: Serialize",
    deserialize = "C::Hash: Deserialize<'de>",
))]
pub(crate) struct Proposal<C>
where
    C: Context,
{
    /// The timestamp when the proposal was created. If finalized, this will be the block's
    /// timestamp.
    pub(super) timestamp: Timestamp,
    /// The proposed block. This must be `None` after the switch block.
    pub(super) maybe_block: Option<C::ConsensusValue>,
    /// The parent round. This is `None` if the proposed block has no parent in this era.
    pub(super) maybe_parent_round_id: Option<RoundId>,
    /// The set of validators that appear to be inactive in this era.
    /// This is `None` in round 0 and in spin proposals.
    pub(super) inactive: Option<BTreeSet<ValidatorIndex>>,
}

impl<C: Context> Proposal<C> {
    /// Creates a new _spin_ proposal: a proposal with no block. This must be used if an ancestor
    /// would be the switch block, since no blocks can come after the switch block.
    ///
    /// A spin proposal never adds a block to the chain. It only keeps the rounds turning, so that
    /// the switch block and any of its ancestors that are not finalized yet can become finalized.
    pub(super) fn spin(timestamp: Timestamp, parent_round_id: RoundId) -> Self {
        Proposal {
            timestamp,
            maybe_block: None,
            maybe_parent_round_id: Some(parent_round_id),
            inactive: None,
        }
    }

    /// Creates a new proposal with the given block and parent round. If the parent round is none
    /// it is proposed as the first block in this era.
    pub(super) fn with_block(
        proposed_block: &ProposedBlock<C>,
        maybe_parent_round_id: Option<RoundId>,
        inactive: impl Iterator<Item = ValidatorIndex>,
    ) -> Self {
        Proposal {
            maybe_block: Some(proposed_block.value().clone()),
            timestamp: proposed_block.context().timestamp(),
            maybe_parent_round_id,
            inactive: maybe_parent_round_id.map(|_| inactive.collect()),
        }
    }

    /// Returns the proposal hash.
    #[cfg(test)] // Only used in tests; in production use HashedProposal below.
    pub(super) fn hash(&self) -> C::Hash {
        let serialized = bincode::serialize(&self).expect("failed to serialize fields");
        <C as Context>::hash(&serialized)
    }
}

/// A proposal with its memoized hash.
#[derive(Clone, Hash, Debug, PartialEq, Eq, DataSize)]
pub(crate) struct HashedProposal<C>
where
    C: Context,
{
    hash: C::Hash,
    proposal: Proposal<C>,
}

impl<C: Context> HashedProposal<C> {
    pub(crate) fn new(proposal: Proposal<C>) -> Self {
        let serialized = bincode::serialize(&proposal).expect("failed to serialize fields");
        let hash = <C as Context>::hash(&serialized);
        HashedProposal { hash, proposal }
    }

    pub(crate) fn hash(&self) -> &C::Hash {
        &self.hash
    }

    pub(crate) fn inner(&self) -> &Proposal<C> {
        &self.proposal
    }

    pub(crate) fn into_inner(self) -> Proposal<C> {
        self.proposal
    }

    pub(crate) fn maybe_block(&self) -> Option<&C::ConsensusValue> {
        self.proposal.maybe_block.as_ref()
    }

    pub(crate) fn timestamp(&self) -> Timestamp {
        self.proposal.timestamp
    }

    pub(crate) fn inactive(&self) -> Option<&BTreeSet<ValidatorIndex>> {
        self.proposal.inactive.as_ref()
    }

    pub(crate) fn maybe_parent_round_id(&self) -> Option<RoundId> {
        self.proposal.maybe_parent_round_id
    }
}

impl<C: Context> fmt::Display for Proposal<C> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match &self.maybe_block {
            None => write!(f, "spin proposal at {}", self.timestamp),
            Some(block) => write!(f, "proposal at {}: {}", self.timestamp, block),
        }
    }
}

impl<C: Context> fmt::Display for HashedProposal<C> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}, hash {}", self.proposal, self.hash)
    }
}
