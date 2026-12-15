use std::{
    collections::{BTreeMap, HashMap, HashSet},
    env, mem,
};

use datasize::DataSize;
use itertools::Itertools;
use once_cell::sync::Lazy;
use tracing::{debug, info, warn};

use casper_types::{Digest, PublicKey, Timestamp, U512};

use crate::{
    components::consensus::{
        cl_context::ClContext,
        consensus_protocol::{ConsensusProtocol, ProposedBlock},
        protocols::{highway::HighwayProtocol, zug::Zug},
    },
    types::{InvalidProposalError, NodeId},
};

const CASPER_ENABLE_DETAILED_CONSENSUS_METRICS_ENV_VAR: &str =
    "CASPER_ENABLE_DETAILED_CONSENSUS_METRICS";
static CASPER_ENABLE_DETAILED_CONSENSUS_METRICS: Lazy<bool> =
    Lazy::new(|| env::var(CASPER_ENABLE_DETAILED_CONSENSUS_METRICS_ENV_VAR).is_ok());

/// A proposed block waiting for validation and dependencies.
#[derive(DataSize)]
pub struct ValidationState {
    /// Whether the block has been validated yet.
    validated: bool,
    /// A list of IDs of accused validators for which we are still missing evidence.
    missing_evidence: Vec<PublicKey>,
}

impl ValidationState {
    fn new(missing_evidence: Vec<PublicKey>) -> Self {
        ValidationState {
            validated: false,
            missing_evidence,
        }
    }

    fn is_complete(&self) -> bool {
        self.validated && self.missing_evidence.is_empty()
    }
}

/// The validation of a proposed block this node was asked to validate.
#[derive(DataSize, Debug)]
enum ProposalValidation {
    /// Running, with the senders of the requests to validate the block which arrived since it
    /// started.
    Running(Vec<NodeId>),
    /// Finished, with the error if the block is invalid.
    Done(Option<Box<InvalidProposalError>>),
}

/// What to do about a request to validate a proposed block.
#[derive(Debug)]
pub(crate) enum ValidationRequest {
    /// Validate the block: no request to validate it came before.
    Start,
    /// Wait for the result of the validation which is running.
    Wait,
    /// Respond with the result of the finished validation: the error if the block is invalid.
    Done(Option<Box<InvalidProposalError>>),
}

/// Identifies a proposed block by the digest of all of it: its payload, its timestamp and its
/// ancestors' payloads.
///
/// Neither a round nor the protocol's hash of the proposal would do. A faulty leader can get two
/// proposals of one round validated, and the protocol's hash names the parent only by its round,
/// while the ancestors decide e.g. whether the block replays a transaction.
#[derive(Clone, Copy, DataSize, Debug, Eq, Hash, PartialEq)]
struct ProposedBlockId(Digest);

impl ProposedBlockId {
    fn new(proposed_block: &ProposedBlock<ClContext>) -> Self {
        let context = proposed_block.context();
        // Encoding the tuple is injective: its fields have fixed lengths or length prefixes.
        let serialized = bincode::serialize(&(
            proposed_block.value(),
            context.timestamp(),
            context.ancestor_values(),
        ))
        .expect("should serialize proposed block");
        ProposedBlockId(Digest::hash(serialized))
    }
}

/// The validations of the proposed blocks this node was asked to validate in an era.
///
/// Consensus asks for a proposed block to be validated once for each peer it arrives from, and
/// again whenever it arrives after it was found invalid. Whether it is valid can depend on this
/// node's state when it is validated, e.g. which transactions are in flight, so validating it again
/// could give another answer. Each proposed block is therefore validated once: every request gets
/// the result of that validation.
#[derive(DataSize, Debug, Default)]
pub(crate) struct ProposalValidations(HashMap<ProposedBlockId, ProposalValidation>);

impl ProposalValidations {
    /// Registers a request from `sender` to validate `proposed_block`.
    pub(crate) fn request(
        &mut self,
        proposed_block: &ProposedBlock<ClContext>,
        sender: NodeId,
    ) -> ValidationRequest {
        let id = ProposedBlockId::new(proposed_block);
        match self.0.get_mut(&id) {
            None => {
                let _ = self.0.insert(id, ProposalValidation::Running(vec![]));
                ValidationRequest::Start
            }
            Some(ProposalValidation::Running(waiting)) => {
                waiting.push(sender);
                ValidationRequest::Wait
            }
            Some(ProposalValidation::Done(maybe_error)) => {
                ValidationRequest::Done(maybe_error.clone())
            }
        }
    }

    /// Records the result of validating `proposed_block`, unless there already is one, and returns
    /// the senders of the requests which wait for it.
    pub(crate) fn finish(
        &mut self,
        proposed_block: &ProposedBlock<ClContext>,
        maybe_error: &Option<Box<InvalidProposalError>>,
    ) -> Vec<NodeId> {
        let validation = self
            .0
            .entry(ProposedBlockId::new(proposed_block))
            .or_insert(ProposalValidation::Running(vec![]));
        match validation {
            ProposalValidation::Done(_) => vec![],
            ProposalValidation::Running(waiting) => {
                let waiting = mem::take(waiting);
                *validation = ProposalValidation::Done(maybe_error.clone());
                waiting
            }
        }
    }
}

pub struct Era {
    /// The consensus protocol instance.
    pub(crate) consensus: Box<dyn ConsensusProtocol<ClContext>>,
    /// The scheduled starting time of this era.
    pub(crate) start_time: Timestamp,
    /// The height of this era's first block.
    pub(crate) start_height: u64,
    /// Pending blocks, waiting for validation and dependencies.
    pub(crate) validation_states: HashMap<ProposedBlock<ClContext>, ValidationState>,
    /// The validations of the blocks proposed in this era.
    pub(crate) proposal_validations: ProposalValidations,
    /// Validators banned in this and the next BONDED_ERAS eras, because they were faulty in the
    /// previous switch block.
    pub(crate) faulty: HashSet<PublicKey>,
    /// Validators that are excluded from proposing new blocks.
    pub(crate) cannot_propose: HashSet<PublicKey>,
    /// Accusations collected in this era so far.
    pub(crate) accusations: HashSet<PublicKey>,
    /// The validator weights.
    pub(crate) validators: BTreeMap<PublicKey, U512>,
}

impl Era {
    pub(crate) fn new(
        consensus: Box<dyn ConsensusProtocol<ClContext>>,
        start_time: Timestamp,
        start_height: u64,
        faulty: HashSet<PublicKey>,
        cannot_propose: HashSet<PublicKey>,
        validators: BTreeMap<PublicKey, U512>,
    ) -> Self {
        Era {
            consensus,
            start_time,
            start_height,
            validation_states: HashMap::new(),
            proposal_validations: ProposalValidations::default(),
            faulty,
            cannot_propose,
            accusations: HashSet::new(),
            validators,
        }
    }

    /// Adds a new block, together with the accusations for which we don't have evidence yet.
    pub(crate) fn add_block(
        &mut self,
        proposed_block: ProposedBlock<ClContext>,
        missing_evidence: Vec<PublicKey>,
    ) {
        self.validation_states
            .insert(proposed_block, ValidationState::new(missing_evidence));
    }

    /// Marks the dependencies of blocks on evidence against validator `pub_key` as resolved and
    /// returns all valid blocks that have no missing dependencies left.
    pub(crate) fn resolve_evidence_and_mark_faulty(
        &mut self,
        pub_key: &PublicKey,
    ) -> Vec<ProposedBlock<ClContext>> {
        for pc in self.validation_states.values_mut() {
            pc.missing_evidence.retain(|pk| pk != pub_key);
        }
        self.consensus.mark_faulty(pub_key);
        let (complete, incomplete): (HashMap<_, _>, HashMap<_, _>) = self
            .validation_states
            .drain()
            .partition(|(_, validation_state)| validation_state.is_complete());
        self.validation_states = incomplete;
        complete.into_keys().collect()
    }

    /// Marks the block payload as valid or invalid. Returns `false` if the block was not present
    /// or is still missing evidence. Otherwise, it returns `true`: The block can now be processed
    /// by the consensus protocol.
    pub(crate) fn resolve_validity(
        &mut self,
        proposed_block: &ProposedBlock<ClContext>,
        valid: bool,
    ) -> bool {
        if valid {
            if let Some(vs) = self.validation_states.get_mut(proposed_block) {
                if !vs.missing_evidence.is_empty() {
                    info!("Cannot resolve validity of proposed block (timestamp {}) due to missing_evidence still present.", proposed_block.context().timestamp());
                    vs.validated = true;
                    return false;
                }
            }
        }
        self.validation_states.remove(proposed_block).is_some()
    }

    /// Adds new accusations from a finalized block.
    pub(crate) fn add_accusations(&mut self, accusations: &[PublicKey]) {
        for pub_key in accusations {
            if !self.faulty.contains(pub_key) {
                self.accusations.insert(pub_key.clone());
            }
        }
    }

    /// Returns all accusations from finalized blocks so far.
    pub(crate) fn accusations(&self) -> Vec<PublicKey> {
        self.accusations.iter().cloned().sorted().collect()
    }

    /// Returns the map of validator weights.
    pub(crate) fn validators(&self) -> &BTreeMap<PublicKey, U512> {
        &self.validators
    }
}

impl DataSize for Era {
    const IS_DYNAMIC: bool = true;

    const STATIC_HEAP_SIZE: usize = 0;

    #[inline]
    fn estimate_heap_size(&self) -> usize {
        // Destructure self, so we can't miss any fields.
        let Era {
            consensus,
            start_time,
            start_height,
            validation_states,
            proposal_validations,
            faulty,
            cannot_propose,
            accusations,
            validators,
        } = self;

        // `DataSize` cannot be made object safe due its use of associated constants. We implement
        // it manually here, downcasting the consensus protocol as a workaround.

        let consensus_heap_size = {
            let any_ref = consensus.as_any();

            if let Some(highway) = any_ref.downcast_ref::<HighwayProtocol<ClContext>>() {
                if *CASPER_ENABLE_DETAILED_CONSENSUS_METRICS {
                    let detailed = (*highway).estimate_detailed_heap_size();
                    match serde_json::to_string(&detailed) {
                        Ok(encoded) => debug!(%encoded, "consensus memory metrics"),
                        Err(err) => warn!(%err, "error encoding consensus memory metrics"),
                    }
                    detailed.total()
                } else {
                    (*highway).estimate_heap_size()
                }
            } else if let Some(zug) = any_ref.downcast_ref::<Zug<ClContext>>() {
                if *CASPER_ENABLE_DETAILED_CONSENSUS_METRICS {
                    let detailed = (*zug).estimate_detailed_heap_size();
                    match serde_json::to_string(&detailed) {
                        Ok(encoded) => debug!(%encoded, "consensus memory metrics"),
                        Err(err) => warn!(%err, "error encoding consensus memory metrics"),
                    }
                    detailed.total()
                } else {
                    (*zug).estimate_heap_size()
                }
            } else {
                warn!("could not downcast consensus protocol to determine heap allocation size");
                0
            }
        };

        consensus_heap_size
            .saturating_add(start_time.estimate_heap_size())
            .saturating_add(start_height.estimate_heap_size())
            .saturating_add(validation_states.estimate_heap_size())
            .saturating_add(proposal_validations.estimate_heap_size())
            .saturating_add(faulty.estimate_heap_size())
            .saturating_add(cannot_propose.estimate_heap_size())
            .saturating_add(accusations.estimate_heap_size())
            .saturating_add(validators.estimate_heap_size())
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use casper_types::{testing::TestRng, Timestamp};

    use super::*;
    use crate::{components::consensus::BlockContext, types::BlockPayload};

    fn proposed_block(timestamp: u64) -> ProposedBlock<ClContext> {
        proposed_block_with(false, timestamp, vec![])
    }

    fn proposed_block_with(
        random_bit: bool,
        timestamp: u64,
        ancestor_values: Vec<Arc<BlockPayload>>,
    ) -> ProposedBlock<ClContext> {
        ProposedBlock::new(
            Arc::new(BlockPayload::new(
                BTreeMap::new(),
                vec![],
                Default::default(),
                random_bit,
                1,
            )),
            BlockContext::new(Timestamp::from(timestamp), ancestor_values),
        )
    }

    #[test]
    fn should_identify_proposed_block_by_all_of_it() {
        let block = proposed_block(1000);
        let id = ProposedBlockId::new(&block);
        // An equal block, e.g. deserialized from another peer's message, is the same block.
        assert_eq!(id, ProposedBlockId::new(&proposed_block(1000)));
        assert_ne!(
            id,
            ProposedBlockId::new(&proposed_block_with(true, 1000, vec![]))
        );
        assert_ne!(id, ProposedBlockId::new(&proposed_block(2000)));
        // A block which differs only in its ancestors is another block: e.g. one ancestor could
        // include one of its transactions.
        let ancestor = Arc::clone(proposed_block(500).value());
        assert_ne!(
            id,
            ProposedBlockId::new(&proposed_block_with(false, 1000, vec![ancestor]))
        );
    }

    #[test]
    fn should_validate_proposed_block_once() {
        let mut rng = TestRng::new();
        let [first, second, third, fourth] = [(); 4].map(|_| NodeId::random(&mut rng));
        let block = proposed_block(1000);
        let other_block = proposed_block(2000);
        let mut validations = ProposalValidations::default();
        let is_unable_to_fetch = |request: ValidationRequest| {
            matches!(
                request,
                ValidationRequest::Done(Some(error))
                    if matches!(*error, InvalidProposalError::UnableToFetch)
            )
        };

        assert!(matches!(
            validations.request(&block, first),
            ValidationRequest::Start
        ));
        // Requests while the block is being validated wait for the result.
        assert!(matches!(
            validations.request(&block, second),
            ValidationRequest::Wait
        ));
        assert!(matches!(
            validations.request(&block, third),
            ValidationRequest::Wait
        ));
        // Another block is validated separately.
        assert!(matches!(
            validations.request(&other_block, first),
            ValidationRequest::Start
        ));

        let error = Some(Box::new(InvalidProposalError::UnableToFetch));
        assert_eq!(validations.finish(&block, &error), vec![second, third]);
        // Later requests get the result right away.
        assert!(is_unable_to_fetch(validations.request(&block, fourth)));
        // The first result stays: the block is not found valid after it was found invalid.
        assert!(validations.finish(&block, &None).is_empty());
        assert!(is_unable_to_fetch(validations.request(&block, first)));

        assert!(validations.finish(&other_block, &None).is_empty());
        assert!(matches!(
            validations.request(&other_block, second),
            ValidationRequest::Done(None)
        ));
    }
}
