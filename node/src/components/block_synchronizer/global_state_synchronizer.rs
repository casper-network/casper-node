#[cfg(test)]
mod tests;

use std::{
    collections::{btree_map::Entry, BTreeMap, BTreeSet, HashMap, HashSet},
    fmt,
};

use datasize::DataSize;
use derive_more::From;
use serde::Serialize;
use thiserror::Error;
use tracing::{debug, error, warn};

use casper_storage::{
    data_access_layer::{PutTrieRequest, PutTrieResult},
    global_state::{error::Error as GlobalStateError, trie::TrieRaw},
};
use casper_types::{BlockHash, Digest, DisplayIter, Timestamp};

use super::{TrieAccumulator, TrieAccumulatorError, TrieAccumulatorEvent, TrieAccumulatorResponse};
use crate::{
    components::Component,
    effect::{
        announcements::PeerBehaviorAnnouncement,
        requests::{
            ContractRuntimeRequest, FetcherRequest, SyncGlobalStateRequest, TrieAccumulatorRequest,
        },
        EffectBuilder, EffectExt, Effects, Responder,
    },
    reactor,
    types::{NodeId, TrieOrChunk},
    NodeRng,
};

const COMPONENT_NAME: &str = "global_state_synchronizer";

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, DataSize, From)]
pub(crate) struct RootHash(Digest);

impl RootHash {
    #[cfg(test)]
    pub(crate) fn new(digest: Digest) -> Self {
        Self(digest)
    }

    pub(crate) fn into_inner(self) -> Digest {
        self.0
    }
}

impl fmt::Display for RootHash {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        self.0.fmt(f)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, DataSize, From)]
pub(crate) struct TrieHash(Digest);

impl fmt::Display for TrieHash {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        self.0.fmt(f)
    }
}

#[derive(Debug, Clone, Error)]
pub(crate) enum Error {
    #[error("trie accumulator encountered an error while fetching a trie; unreliable peers {}", DisplayIter::new(.0))]
    TrieAccumulator(Vec<NodeId>),
    #[error("Failed to persist trie element in global state: {0}; unreliable peers {}", DisplayIter::new(.1))]
    PutTrie(GlobalStateError, Vec<NodeId>),
    #[error("no peers available to ask for a trie")]
    NoPeersAvailable,
    #[error("received request for {hash_requested} while syncing another root hash: {hash_being_synced}")]
    ProcessingAnotherRequest {
        hash_being_synced: Digest,
        hash_requested: Digest,
    },
}

#[derive(Debug, Clone)]
pub(crate) struct Response {
    hash: RootHash,
    unreliable_peers: Vec<NodeId>,
}

impl Response {
    pub(crate) fn new(hash: RootHash, unreliable_peers: Vec<NodeId>) -> Self {
        Self {
            hash,
            unreliable_peers,
        }
    }

    pub(crate) fn hash(&self) -> &RootHash {
        &self.hash
    }

    pub(crate) fn unreliable_peers(self) -> Vec<NodeId> {
        self.unreliable_peers
    }
}

#[derive(Debug, From, Serialize)]
pub(crate) enum Event {
    #[from]
    Request(SyncGlobalStateRequest),
    GetPeers(Vec<NodeId>),
    FetchedTrie {
        trie_hash: TrieHash,
        trie_accumulator_result: Result<TrieAccumulatorResponse, TrieAccumulatorError>,
    },
    PutTrieResult {
        #[serde(skip)]
        raw: TrieRaw,
        #[serde(skip)]
        result: PutTrieResult,
    },
    #[from]
    TrieAccumulator(TrieAccumulatorEvent),
}

#[derive(Debug, DataSize)]
struct RequestState {
    block_hashes: HashSet<BlockHash>,
    responders: Vec<Responder<Result<Response, Error>>>,
    unreliable_peers: HashSet<NodeId>,
}

impl RequestState {
    fn new(request: SyncGlobalStateRequest) -> Self {
        let mut block_hashes = HashSet::new();
        block_hashes.insert(request.block_hash);
        Self {
            block_hashes,
            responders: vec![request.responder],
            unreliable_peers: HashSet::new(),
        }
    }

    /// Extends the responders based on an additional request.
    fn add_request(&mut self, request: SyncGlobalStateRequest) {
        self.block_hashes.insert(request.block_hash);
        self.responders.push(request.responder);
    }

    /// Consumes this request state and sends the response on all responders.
    fn respond(self, response: Result<Response, Error>) -> Effects<Event> {
        self.responders
            .into_iter()
            .flat_map(|responder| responder.respond(response.clone()).ignore())
            .collect()
    }
}

#[derive(Debug, DataSize)]
struct TrieAwaitingChildren {
    trie_raw: TrieRaw,
    missing_children: HashSet<TrieHash>,
}

impl TrieAwaitingChildren {
    fn new(trie_raw: TrieRaw, missing_children: Vec<TrieHash>) -> Self {
        Self {
            trie_raw,
            missing_children: missing_children.into_iter().collect(),
        }
    }

    /// Handles `written_trie` being written to the database - removes the trie as a dependency and
    /// returns the next trie to be downloaded.
    fn trie_written(&mut self, written_trie: TrieHash) {
        self.missing_children.remove(&written_trie);
    }

    fn ready_to_be_written(&self) -> bool {
        self.missing_children.is_empty()
    }

    fn into_trie_raw(self) -> TrieRaw {
        self.trie_raw
    }
}

#[derive(Debug, Default, DataSize)]
struct FetchQueue {
    queue: Vec<TrieHash>,
    /// set of the same values that are in the queue - so that we can quickly check that we do not
    /// duplicate the same entry in the queue
    hashes_set: HashSet<TrieHash>,
}

impl FetchQueue {
    fn insert(&mut self, trie_hash: TrieHash) {
        if self.hashes_set.insert(trie_hash) {
            self.queue.push(trie_hash);
        }
    }

    fn take(&mut self, num_to_take: usize) -> Vec<TrieHash> {
        // `to_return` will contain `num_to_take` elements from the end of the queue (or all of
        // them if `num_to_take` is greater than queue length).
        // Taking elements from the end will essentially make our traversal depth-first instead of
        // breadth-first.
        let to_return = self
            .queue
            .split_off(self.queue.len().saturating_sub(num_to_take));
        // remove the returned hashes from the "duplication prevention" set
        for returned_hash in &to_return {
            self.hashes_set.remove(returned_hash);
        }
        to_return
    }

    fn handle_request_cancelled(&mut self) {
        self.queue = vec![];
        self.hashes_set = HashSet::new();
    }
}

#[derive(Debug, DataSize)]
pub(super) struct GlobalStateSynchronizer {
    max_parallel_trie_fetches: usize,
    max_parallel_requests: usize,
    trie_accumulator: TrieAccumulator,
    /// The global states being synced. They share all of the fields below, so that a trie which is
    /// part of several of them is fetched and stored only once.
    request_states: BTreeMap<RootHash, RequestState>,
    tries_awaiting_children: BTreeMap<TrieHash, TrieAwaitingChildren>,
    /// For every missing child, the tries in `tries_awaiting_children` that are waiting for it.
    parents_by_missing_child: HashMap<TrieHash, BTreeSet<TrieHash>>,
    fetch_queue: FetchQueue,
    in_flight: HashSet<TrieHash>,
    last_progress: Option<Timestamp>,
}

impl GlobalStateSynchronizer {
    pub(super) fn new(max_parallel_trie_fetches: usize, max_parallel_requests: usize) -> Self {
        Self {
            max_parallel_trie_fetches,
            max_parallel_requests,
            trie_accumulator: TrieAccumulator::new(),
            request_states: Default::default(),
            tries_awaiting_children: Default::default(),
            parents_by_missing_child: Default::default(),
            fetch_queue: Default::default(),
            in_flight: Default::default(),
            last_progress: None,
        }
    }

    fn touch(&mut self) {
        self.last_progress = Some(Timestamp::now());
    }

    pub(super) fn last_progress(&self) -> Option<Timestamp> {
        self.last_progress
    }

    fn handle_request<REv>(
        &mut self,
        request: SyncGlobalStateRequest,
        effect_builder: EffectBuilder<REv>,
    ) -> Effects<Event>
    where
        REv: From<TrieAccumulatorRequest> + From<ContractRuntimeRequest> + Send,
    {
        let state_root_hash = request.state_root_hash;

        let mut effects =
            if let Some(state) = self.request_states.get_mut(&RootHash(state_root_hash)) {
                state.add_request(request);
                self.touch();
                Effects::new()
            } else {
                match self.request_states.keys().next() {
                    Some(root_hash) if self.request_states.len() >= self.max_parallel_requests => {
                        return request
                            .responder
                            .respond(Err(Error::ProcessingAnotherRequest {
                                hash_being_synced: root_hash.0,
                                hash_requested: state_root_hash,
                            }))
                            .ignore();
                    }
                    _ => {
                        self.request_states
                            .insert(RootHash(state_root_hash), RequestState::new(request));
                        self.touch();
                        self.enqueue_trie_for_fetching(effect_builder, TrieHash(state_root_hash))
                    }
                }
            };

        debug!(
            %state_root_hash,
            fetch_queue_length = self.fetch_queue.queue.len(),
            tries_awaiting_children_length = self.tries_awaiting_children.len(),
            "handle_request"
        );

        effects.extend(self.parallel_fetch(effect_builder));

        effects
    }

    fn parallel_fetch<REv>(&mut self, effect_builder: EffectBuilder<REv>) -> Effects<Event> {
        effect_builder
            .immediately()
            .event(|()| Event::GetPeers(vec![]))
    }

    fn parallel_fetch_with_peers<REv>(
        &mut self,
        peers: Vec<NodeId>,
        effect_builder: EffectBuilder<REv>,
    ) -> Effects<Event>
    where
        REv: From<TrieAccumulatorRequest> + Send,
    {
        let mut effects = Effects::new();

        if self.request_states.is_empty() {
            debug!("called parallel_fetch while not processing any requests");
            return effects;
        }

        // Just to not overdo parallel trie fetches in small networks. 5000 parallel trie fetches
        // seemed to be fine in networks of 100 peers, so we set the limit at 50 * number of peers.
        let max_parallel_trie_fetches = self.max_parallel_trie_fetches.min(peers.len() * 50);

        // if we're not finished, figure out how many new fetching tasks we can start
        let num_fetches_to_start = max_parallel_trie_fetches.saturating_sub(self.in_flight.len());

        debug!(
            max_parallel_trie_fetches,
            in_flight_length = self.in_flight.len(),
            fetch_queue_length = self.fetch_queue.queue.len(),
            num_fetches_to_start,
            "parallel_fetch"
        );

        let to_fetch = self.fetch_queue.take(num_fetches_to_start);

        if peers.is_empty() {
            // if we have no peers, fail - trie accumulator would return an error, anyway
            debug!("no peers available, cancelling all requests");
            let root_hashes = self.request_states.keys().copied().collect();
            return self.cancel_requests(root_hashes, |_| Error::NoPeersAvailable);
        }

        for trie_hash in to_fetch {
            if self.in_flight.insert(trie_hash) {
                effects.extend(effect_builder.fetch_trie(trie_hash.0, peers.clone()).event(
                    move |trie_accumulator_result| Event::FetchedTrie {
                        trie_hash,
                        trie_accumulator_result,
                    },
                ));
            }
        }

        effects
    }

    fn handle_fetched_trie<REv>(
        &mut self,
        trie_hash: TrieHash,
        trie_accumulator_result: Result<TrieAccumulatorResponse, TrieAccumulatorError>,
        effect_builder: EffectBuilder<REv>,
    ) -> Effects<Event>
    where
        REv: From<TrieAccumulatorRequest> + From<ContractRuntimeRequest> + Send,
    {
        // A result of `false` probably indicates that this is a stale fetch from a previously
        // cancelled request - we shouldn't cancel the current request if the result is an error in
        // such a case.
        let in_flight_was_present = self.in_flight.remove(&trie_hash);

        debug!(
            %trie_hash,
            in_flight_length = self.in_flight.len(),
            fetch_queue_length = self.fetch_queue.queue.len(),
            requests = self.request_states.len(),
            "handle_fetched_trie"
        );

        let trie_raw = match trie_accumulator_result {
            Ok(response) => {
                self.register_unreliable_peers(trie_hash, response.unreliable_peers());
                response.trie()
            }
            Err(error) => {
                debug!(%error, "error fetching a trie");
                let new_unreliable_peers = match error {
                    TrieAccumulatorError::Absent(_, _, unreliable_peers)
                    | TrieAccumulatorError::PeersExhausted(_, unreliable_peers) => unreliable_peers,
                    TrieAccumulatorError::NoPeers(_) => {
                        // Trie accumulator did not have any peers to download from
                        // so the request will be canceled with no peers to report
                        vec![]
                    }
                };
                debug!(%trie_hash, "unreliable peers for requesting trie, cancelling dependent requests");
                let mut effects = if in_flight_was_present {
                    self.register_unreliable_peers(trie_hash, &new_unreliable_peers);
                    let root_hashes = self.dependent_requests(trie_hash);
                    self.cancel_requests(root_hashes, Error::TrieAccumulator)
                } else {
                    Effects::new()
                };

                // continue fetching other requests if any
                // there might be none if we are processing fetch responses that were in flight when we
                // cancelled a request
                if !self.request_states.is_empty() {
                    effects.extend(self.parallel_fetch(effect_builder));
                }
                return effects;
            }
        };

        self.touch();

        let request = PutTrieRequest::new((*trie_raw).clone());
        effect_builder
            .put_trie_if_all_children_present(request)
            .event(move |put_trie_result| Event::PutTrieResult {
                raw: *trie_raw,
                result: put_trie_result,
            })
    }

    /// Returns the root hashes of all the requests which can't be finished without the given trie.
    fn dependent_requests(&self, trie_hash: TrieHash) -> Vec<RootHash> {
        let mut visited = HashSet::from([trie_hash]);
        let mut to_visit = vec![trie_hash];
        while let Some(trie_hash) = to_visit.pop() {
            if let Some(parents) = self.parents_by_missing_child.get(&trie_hash) {
                to_visit.extend(parents.iter().filter(|parent| visited.insert(**parent)));
            }
        }
        self.request_states
            .keys()
            .filter(|root_hash| visited.contains(&TrieHash(root_hash.0)))
            .copied()
            .collect()
    }

    fn register_unreliable_peers(&mut self, trie_hash: TrieHash, unreliable_peers: &[NodeId]) {
        if unreliable_peers.is_empty() {
            return;
        }
        for root_hash in self.dependent_requests(trie_hash) {
            if let Some(request_state) = self.request_states.get_mut(&root_hash) {
                request_state.unreliable_peers.extend(unreliable_peers);
            }
        }
    }

    /// Cancels the given requests. `error` is called with the unreliable peers of each of them.
    fn cancel_requests(
        &mut self,
        root_hashes: Vec<RootHash>,
        error: impl Fn(Vec<NodeId>) -> Error,
    ) -> Effects<Event> {
        let mut effects = Effects::new();
        for root_hash in root_hashes {
            if let Some(request_state) = self.request_states.remove(&root_hash) {
                debug!(%root_hash, "cancelling request");
                let unreliable_peers = request_state.unreliable_peers.iter().copied().collect();
                effects.extend(request_state.respond(Err(error(unreliable_peers))));
            }
        }
        // As long as there are other requests, they may need what is queued or in flight.
        if self.request_states.is_empty() {
            self.fetch_queue.handle_request_cancelled();
            self.in_flight = HashSet::new();
        }
        effects
    }

    fn handle_put_trie_result<REv>(
        &mut self,
        requested_hash: Digest,
        put_trie_result: PutTrieResult,
        effect_builder: EffectBuilder<REv>,
    ) -> Effects<Event>
    where
        REv: From<TrieAccumulatorRequest> + From<ContractRuntimeRequest> + Send,
    {
        let mut effects = Effects::new();

        match put_trie_result {
            PutTrieResult::Success { hash } if hash == requested_hash => {
                effects.extend(self.handle_trie_written(effect_builder, TrieHash(hash)))
            }
            PutTrieResult::Success { hash } => {
                error!(
                    %hash,
                    %requested_hash,
                    "trie was stored under a different hash than was used to request it - \
                    it's a bug"
                );
            }
            PutTrieResult::Failure(GlobalStateError::MissingTrieNodeChildren(
                trie_hash,
                trie_raw,
                missing_children,
            )) => effects.extend(self.handle_trie_missing_children(
                effect_builder,
                TrieHash(trie_hash),
                trie_raw,
                missing_children.into_iter().map(TrieHash).collect(),
            )),
            PutTrieResult::Failure(gse) => {
                warn!(%requested_hash, %gse, "couldn't put trie into global state");
                let root_hashes = self.dependent_requests(TrieHash(requested_hash));
                effects.extend(self.cancel_requests(root_hashes, |unreliable_peers| {
                    Error::PutTrie(gse.clone(), unreliable_peers)
                }));
            }
        }

        // there can be none if we're processing a result of a fetch that was in flight when a
        // request got cancelled
        if !self.request_states.is_empty() {
            effects.extend(self.parallel_fetch(effect_builder));
        }

        effects
    }

    fn handle_trie_written<REv>(
        &mut self,
        effect_builder: EffectBuilder<REv>,
        written_trie: TrieHash,
    ) -> Effects<Event>
    where
        REv: From<TrieAccumulatorRequest> + From<ContractRuntimeRequest> + Send,
    {
        self.touch();

        // Remove the written trie from dependencies of the tries that are waiting for it, and
        // collect those that are not waiting for anything else.
        let mut ready_tries = Vec::new();
        for parent in self
            .parents_by_missing_child
            .remove(&written_trie)
            .unwrap_or_default()
        {
            if let Entry::Occupied(mut entry) = self.tries_awaiting_children.entry(parent) {
                entry.get_mut().trie_written(written_trie);
                if entry.get().ready_to_be_written() {
                    ready_tries.push(entry.remove());
                }
            }
        }
        debug!(
            ready_tries = ready_tries.len(),
            still_incomplete = self.tries_awaiting_children.len(),
            "handle_trie_written"
        );

        let mut effects: Effects<Event> = ready_tries
            .into_iter()
            .flat_map(|trie_awaiting| {
                let trie_raw = trie_awaiting.into_trie_raw();
                let request = PutTrieRequest::new(trie_raw.clone());
                effect_builder
                    .put_trie_if_all_children_present(request)
                    .event(move |result| Event::PutTrieResult {
                        raw: trie_raw,
                        result,
                    })
            })
            .collect();

        // If there is a request state associated with the trie we just wrote, it means that it was
        // a root trie and we can report fetching to be finished.
        let root_hash = RootHash(written_trie.0);
        if let Some(request_state) = self.request_states.remove(&root_hash) {
            debug!(%root_hash, "finishing request");
            let unreliable_peers = request_state.unreliable_peers.iter().copied().collect();
            effects.extend(request_state.respond(Ok(Response::new(root_hash, unreliable_peers))));
        }

        effects
    }

    fn enqueue_trie_for_fetching<REv>(
        &mut self,
        effect_builder: EffectBuilder<REv>,
        trie_hash: TrieHash,
    ) -> Effects<Event>
    where
        REv: From<ContractRuntimeRequest> + Send,
    {
        // we might have fetched it already!
        if let Some(trie_awaiting) = self.tries_awaiting_children.get_mut(&trie_hash) {
            // simulate fetching having been completed in order to start fetching any children that
            // might be still missing
            let trie_raw = trie_awaiting.trie_raw.clone();
            let request = PutTrieRequest::new(trie_raw.clone());
            effect_builder
                .put_trie_if_all_children_present(request)
                .event(move |result| Event::PutTrieResult {
                    raw: trie_raw,
                    result,
                })
        } else {
            // otherwise, add to the queue
            self.fetch_queue.insert(trie_hash);
            Effects::new()
        }
    }

    fn handle_trie_missing_children<REv>(
        &mut self,
        effect_builder: EffectBuilder<REv>,
        trie_hash: TrieHash,
        trie_raw: TrieRaw,
        missing_children: Vec<TrieHash>,
    ) -> Effects<Event>
    where
        REv: From<TrieAccumulatorRequest> + From<ContractRuntimeRequest> + Send,
    {
        if self.request_states.is_empty() {
            // this can be valid if we're processing a fetch result that was in flight while we
            // were cancelling a request - but we don't want to continue queueing further tries for
            // fetching
            return Effects::new();
        }

        self.touch();

        let mut effects: Effects<Event> = missing_children
            .iter()
            .flat_map(|child| self.enqueue_trie_for_fetching(effect_builder, *child))
            .collect();
        for child in &missing_children {
            self.parents_by_missing_child
                .entry(*child)
                .or_default()
                .insert(trie_hash);
        }
        self.tries_awaiting_children.insert(
            trie_hash,
            TrieAwaitingChildren::new(trie_raw, missing_children),
        );
        effects.extend(self.parallel_fetch(effect_builder));
        effects
    }
}

impl<REv> Component<REv> for GlobalStateSynchronizer
where
    REv: From<TrieAccumulatorRequest>
        + From<ContractRuntimeRequest>
        + From<FetcherRequest<TrieOrChunk>>
        + From<PeerBehaviorAnnouncement>
        + Send,
{
    type Event = Event;

    fn handle_event(
        &mut self,
        effect_builder: EffectBuilder<REv>,
        rng: &mut NodeRng,
        event: Self::Event,
    ) -> Effects<Self::Event> {
        match event {
            Event::Request(request) => self.handle_request(request, effect_builder),
            Event::GetPeers(peers) => self.parallel_fetch_with_peers(peers, effect_builder),
            Event::FetchedTrie {
                trie_hash,
                trie_accumulator_result,
            } => self.handle_fetched_trie(trie_hash, trie_accumulator_result, effect_builder),
            Event::PutTrieResult {
                raw: trie_raw,
                result: put_trie_result,
            } => self.handle_put_trie_result(trie_raw.hash(), put_trie_result, effect_builder),
            Event::TrieAccumulator(event) => reactor::wrap_effects(
                Event::TrieAccumulator,
                self.trie_accumulator
                    .handle_event(effect_builder, rng, event),
            ),
        }
    }

    fn name(&self) -> &str {
        COMPONENT_NAME
    }
}
