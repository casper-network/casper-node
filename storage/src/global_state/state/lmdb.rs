use itertools::Itertools;
use std::{ops::Deref, sync::Arc};
use tracing::{error, warn};

use lmdb::{DatabaseFlags, RwTransaction};

use tempfile::TempDir;

use casper_types::{
    execution::{Effects, TransformKindV2, TransformV2},
    global_state::TrieMerkleProof,
    Digest, Key, StoredValue,
};

use super::CommitError;
use crate::{
    data_access_layer::{
        DataAccessLayer, FlushRequest, FlushResult, PutTrieRequest, PutTrieResult, TrieElement,
        TrieRequest, TrieResult,
    },
    global_state::{
        error::Error as GlobalStateError,
        state::{
            commit, put_stored_values, scratch::ScratchGlobalState, CommitProvider,
            ScratchProvider, StateProvider, StateReader,
        },
        store::Store,
        transaction_source::{lmdb::LmdbEnvironment, Transaction, TransactionSource},
        trie::{operations::create_hashed_empty_trie, Trie, TrieRaw},
        trie_store::{
            lmdb::{LmdbTrieStore, ScratchTrieStore},
            operations::{
                keys_with_prefix, missing_children, prune, put_trie, read, read_with_proof,
                ReadResult, TriePruneResult,
            },
        },
        DEFAULT_ENABLE_ENTITY, DEFAULT_MAX_DB_SIZE, DEFAULT_MAX_QUERY_DEPTH, DEFAULT_MAX_READERS,
    },
    tracking_copy::TrackingCopy,
};

/// Global state implemented against LMDB as a backing data store.
pub struct LmdbGlobalState {
    /// Environment for LMDB.
    pub(crate) environment: Arc<LmdbEnvironment>,
    /// Trie store held within LMDB.
    pub(crate) trie_store: Arc<LmdbTrieStore>,
    /// Empty root hash used for a new trie.
    pub(crate) empty_root_hash: Digest,
    /// Max query depth
    pub max_query_depth: u64,
    /// Enable the addressable entity and migrate accounts/contracts to entities.
    pub enable_entity: bool,
}

/// Represents a "view" of global state at a particular root hash.
pub struct LmdbGlobalStateView {
    /// Environment for LMDB.
    pub(crate) environment: Arc<LmdbEnvironment>,
    /// Trie store held within LMDB.
    pub(crate) store: Arc<LmdbTrieStore>,
    /// Root hash of this "view".
    pub(crate) root_hash: Digest,
}

impl LmdbGlobalState {
    /// Creates an empty state from an existing environment and trie_store.
    pub fn empty(
        environment: Arc<LmdbEnvironment>,
        trie_store: Arc<LmdbTrieStore>,
        max_query_depth: u64,
        enable_entity: bool,
    ) -> Result<Self, GlobalStateError> {
        let root_hash: Digest = {
            let (root_hash, root) = compute_empty_root_hash()?;
            let mut txn = environment.create_read_write_txn()?;
            trie_store.put(&mut txn, &root_hash, &root)?;
            txn.commit()?;
            environment.env().sync(true)?;
            root_hash
        };
        Ok(LmdbGlobalState::new(
            environment,
            trie_store,
            root_hash,
            max_query_depth,
            enable_entity,
        ))
    }

    /// Creates a state from an existing environment, store, and root_hash.
    /// Intended to be used for testing.
    pub fn new(
        environment: Arc<LmdbEnvironment>,
        trie_store: Arc<LmdbTrieStore>,
        empty_root_hash: Digest,
        max_query_depth: u64,
        enable_entity: bool,
    ) -> Self {
        LmdbGlobalState {
            environment,
            trie_store,
            empty_root_hash,
            max_query_depth,
            enable_entity,
        }
    }

    /// Creates an in-memory cache for changes written.
    pub fn create_scratch(&self) -> ScratchGlobalState {
        ScratchGlobalState::new(
            Arc::clone(&self.environment),
            Arc::clone(&self.trie_store),
            self.empty_root_hash,
            self.max_query_depth,
            self.enable_entity,
        )
    }

    /// Persists several trie elements in a single transaction.
    ///
    /// Results are returned in the order of `requests`. As with `put_trie`, an element is only
    /// stored if all of its children are already present, which includes children stored earlier in
    /// the same batch. Nothing in the batch is visible to readers until all of it is committed.
    pub fn put_tries(&self, requests: Vec<PutTrieRequest>) -> Vec<PutTrieResult> {
        match self.try_put_tries(&requests) {
            Ok(results) => results,
            Err(error) => {
                // The transaction was rolled back. Retry one by one, so that a single bad element
                // cannot fail the others.
                warn!(%error, "failed to store a batch of tries, storing them individually");
                requests
                    .into_iter()
                    .map(|request| self.put_trie(request))
                    .collect()
            }
        }
    }

    fn try_put_tries(
        &self,
        requests: &[PutTrieRequest],
    ) -> Result<Vec<PutTrieResult>, GlobalStateError> {
        let mut txn = self.environment.create_read_write_txn()?;
        let mut results = Vec::with_capacity(requests.len());
        for request in requests {
            let bytes = request.raw().inner();
            let missing = missing_children::<
                Key,
                StoredValue,
                RwTransaction,
                LmdbTrieStore,
                GlobalStateError,
            >(&txn, &self.trie_store, bytes);
            results.push(match missing {
                Ok(missing) if missing.is_empty() => {
                    let hash = put_trie::<
                        Key,
                        StoredValue,
                        RwTransaction,
                        LmdbTrieStore,
                        GlobalStateError,
                    >(&mut txn, &self.trie_store, bytes)?;
                    PutTrieResult::Success { hash }
                }
                Ok(missing) => PutTrieResult::Failure(GlobalStateError::MissingTrieNodeChildren(
                    Digest::hash_into_chunks_if_necessary(bytes),
                    request.raw().clone(),
                    missing,
                )),
                Err(error) => PutTrieResult::Failure(error),
            });
        }
        txn.commit()?;
        Ok(results)
    }

    /// Gets a scratch trie store.
    pub(crate) fn get_scratch_store(&self) -> ScratchTrieStore {
        ScratchTrieStore::new(Arc::clone(&self.trie_store), Arc::clone(&self.environment))
    }

    /// Write stored values to LMDB.
    pub fn put_stored_values(
        &self,
        prestate_hash: Digest,
        stored_values: Vec<(Key, StoredValue)>,
    ) -> Result<Digest, GlobalStateError> {
        let scratch_trie = self.get_scratch_store();
        let new_state_root = put_stored_values::<_, _, GlobalStateError>(
            &scratch_trie,
            &scratch_trie,
            prestate_hash,
            stored_values,
        )?;
        scratch_trie.write_root_to_db(new_state_root)?;
        Ok(new_state_root)
    }

    /// Get a reference to the lmdb global state's environment.
    #[must_use]
    pub fn environment(&self) -> &LmdbEnvironment {
        &self.environment
    }

    /// Get a reference to the lmdb global state's trie store.
    #[must_use]
    pub fn trie_store(&self) -> &LmdbTrieStore {
        &self.trie_store
    }

    /// Returns an initial, empty root hash of the underlying trie.
    pub fn empty_state_root_hash(&self) -> Digest {
        self.empty_root_hash
    }
}

fn compute_empty_root_hash() -> Result<(Digest, Trie<Key, StoredValue>), GlobalStateError> {
    let (root_hash, root) = create_hashed_empty_trie::<Key, StoredValue>()?;
    Ok((root_hash, root))
}

impl StateReader<Key, StoredValue> for LmdbGlobalStateView {
    type Error = GlobalStateError;

    fn read(&self, key: &Key) -> Result<Option<StoredValue>, Self::Error> {
        let txn = self.environment.create_read_txn()?;
        let ret = match read::<Key, StoredValue, lmdb::RoTransaction, LmdbTrieStore, Self::Error>(
            &txn,
            self.store.deref(),
            &self.root_hash,
            key,
        )? {
            ReadResult::Found(value) => Some(value),
            ReadResult::NotFound => None,
            ReadResult::RootNotFound => panic!("LmdbGlobalState has invalid root"),
        };
        txn.commit()?;
        Ok(ret)
    }

    fn read_with_proof(
        &self,
        key: &Key,
    ) -> Result<Option<TrieMerkleProof<Key, StoredValue>>, Self::Error> {
        let txn = self.environment.create_read_txn()?;
        let ret = match read_with_proof::<
            Key,
            StoredValue,
            lmdb::RoTransaction,
            LmdbTrieStore,
            Self::Error,
        >(&txn, self.store.deref(), &self.root_hash, key)?
        {
            ReadResult::Found(value) => Some(value),
            ReadResult::NotFound => None,
            ReadResult::RootNotFound => panic!("LmdbGlobalState has invalid root"),
        };
        txn.commit()?;
        Ok(ret)
    }

    fn keys_with_prefix(&self, prefix: &[u8]) -> Result<Vec<Key>, Self::Error> {
        let txn = self.environment.create_read_txn()?;
        let keys_iter = keys_with_prefix::<Key, StoredValue, _, _>(
            &txn,
            self.store.deref(),
            &self.root_hash,
            prefix,
        );
        let mut ret = Vec::new();
        for result in keys_iter {
            let key = result?;
            ret.push(key)
        }
        txn.commit()?;
        Ok(ret)
    }
}

impl CommitProvider for LmdbGlobalState {
    fn commit_effects(
        &self,
        prestate_hash: Digest,
        effects: Effects,
    ) -> Result<Digest, GlobalStateError> {
        commit::<LmdbEnvironment, LmdbTrieStore, GlobalStateError>(
            &self.environment,
            &self.trie_store,
            prestate_hash,
            effects,
        )
    }

    fn commit_values(
        &self,
        prestate_hash: Digest,
        values_to_write: Vec<(Key, StoredValue)>,
        keys_to_prune: std::collections::BTreeSet<Key>,
    ) -> Result<Digest, GlobalStateError> {
        let post_write_hash = put_stored_values::<LmdbEnvironment, LmdbTrieStore, GlobalStateError>(
            &self.environment,
            &self.trie_store,
            prestate_hash,
            values_to_write,
        )?;

        let mut txn = self.environment.create_read_write_txn()?;

        let maybe_root: Option<Trie<Key, StoredValue>> =
            self.trie_store.get(&txn, &post_write_hash)?;

        if maybe_root.is_none() {
            return Err(CommitError::RootNotFound(post_write_hash).into());
        };

        let mut state_hash = post_write_hash;

        for key in keys_to_prune.into_iter() {
            let prune_result = prune::<Key, StoredValue, _, LmdbTrieStore, GlobalStateError>(
                &mut txn,
                &self.trie_store,
                &state_hash,
                &key,
            )?;

            match prune_result {
                TriePruneResult::Pruned(root_hash) => {
                    state_hash = root_hash;
                }
                TriePruneResult::MissingKey => {
                    warn!("commit: pruning attempt failed for {}", key);
                }
                TriePruneResult::RootNotFound => {
                    error!(?state_hash, ?key, "commit: root not found");
                    return Err(CommitError::WriteRootNotFound(state_hash).into());
                }
                TriePruneResult::Failure(gse) => {
                    return Err(gse);
                }
            }
        }

        txn.commit()?;

        Ok(state_hash)
    }
}

impl StateProvider for LmdbGlobalState {
    type Reader = LmdbGlobalStateView;

    fn flush(&self, _: FlushRequest) -> FlushResult {
        if self.environment.is_manual_sync_enabled() {
            match self.environment.sync() {
                Ok(_) => FlushResult::Success,
                Err(err) => FlushResult::Failure(err.into()),
            }
        } else {
            FlushResult::ManualSyncDisabled
        }
    }

    fn checkout(&self, state_hash: Digest) -> Result<Option<Self::Reader>, GlobalStateError> {
        let txn = self.environment.create_read_txn()?;
        let maybe_root: Option<Trie<Key, StoredValue>> = self.trie_store.get(&txn, &state_hash)?;
        let maybe_state = maybe_root.map(|_| LmdbGlobalStateView {
            environment: Arc::clone(&self.environment),
            store: Arc::clone(&self.trie_store),
            root_hash: state_hash,
        });
        txn.commit()?;
        Ok(maybe_state)
    }

    fn tracking_copy(
        &self,
        hash: Digest,
    ) -> Result<Option<TrackingCopy<Self::Reader>>, GlobalStateError> {
        match self.checkout(hash)? {
            Some(reader) => Ok(Some(TrackingCopy::new(reader, self.max_query_depth))),
            None => Ok(None),
        }
    }

    fn empty_root(&self) -> Digest {
        self.empty_root_hash
    }

    fn trie(&self, request: TrieRequest) -> TrieResult {
        let key = request.trie_key();
        let txn = match self.environment.create_read_txn() {
            Ok(ro) => ro,
            Err(err) => return TrieResult::Failure(err.into()),
        };
        let raw = match Store::<Digest, Trie<Digest, StoredValue>>::get_raw(
            &*self.trie_store,
            &txn,
            &key,
        ) {
            Ok(Some(bytes)) => TrieRaw::new(bytes),
            Ok(None) => {
                return TrieResult::ValueNotFound(key.to_string());
            }
            Err(err) => {
                return TrieResult::Failure(err);
            }
        };
        match txn.commit() {
            Ok(_) => match request.chunk_id() {
                Some(chunk_id) => TrieResult::Success {
                    element: TrieElement::Chunked(raw, chunk_id),
                },
                None => TrieResult::Success {
                    element: TrieElement::Raw(raw),
                },
            },
            Err(err) => TrieResult::Failure(err.into()),
        }
    }

    /// Persists a trie element.
    fn put_trie(&self, request: PutTrieRequest) -> PutTrieResult {
        // We only allow bottom-up persistence of trie elements.
        // Thus we do not persist the element unless we already have all of its descendants
        // persisted. It is safer to throw away the element and rely on a follow up attempt
        // to reacquire it later than to allow it to be persisted which would allow runtime
        // access to acquire a root hash that is missing one or more children which will
        // result in undefined behavior if a process attempts to access elements below that
        // root which are not held locally.
        let bytes = request.raw().inner();
        match self.missing_children(bytes) {
            Ok(missing_children) => {
                if !missing_children.is_empty() {
                    let hash = Digest::hash_into_chunks_if_necessary(bytes);
                    return PutTrieResult::Failure(GlobalStateError::MissingTrieNodeChildren(
                        hash,
                        request.take_raw(),
                        missing_children,
                    ));
                }
            }
            Err(err) => return PutTrieResult::Failure(err),
        };

        match self.environment.create_read_write_txn() {
            Ok(mut txn) => {
                match put_trie::<Key, StoredValue, RwTransaction, LmdbTrieStore, GlobalStateError>(
                    &mut txn,
                    &self.trie_store,
                    bytes,
                ) {
                    Ok(hash) => match txn.commit() {
                        Ok(_) => PutTrieResult::Success { hash },
                        Err(err) => PutTrieResult::Failure(err.into()),
                    },
                    Err(err) => PutTrieResult::Failure(err),
                }
            }
            Err(err) => PutTrieResult::Failure(err.into()),
        }
    }

    /// Finds all of the keys of missing directly descendant `Trie<K,V>` values.
    fn missing_children(&self, trie_raw: &[u8]) -> Result<Vec<Digest>, GlobalStateError> {
        let txn = self.environment.create_read_txn()?;
        let missing_hashes = missing_children::<
            Key,
            StoredValue,
            lmdb::RoTransaction,
            LmdbTrieStore,
            GlobalStateError,
        >(&txn, self.trie_store.deref(), trie_raw)?;
        txn.commit()?;
        Ok(missing_hashes)
    }

    fn enable_entity(&self) -> bool {
        self.enable_entity
    }
}

impl ScratchProvider for DataAccessLayer<LmdbGlobalState> {
    /// Provide a local cached-only version of engine-state.
    fn get_scratch_global_state(&self) -> ScratchGlobalState {
        self.state().create_scratch()
    }

    /// Writes state cached in an `EngineState<ScratchEngineState>` to LMDB.
    fn write_scratch_to_db(
        &self,
        state_root_hash: Digest,
        scratch_global_state: ScratchGlobalState,
    ) -> Result<Digest, GlobalStateError> {
        let (stored_values, keys_to_prune) = scratch_global_state.into_inner();
        let post_state_hash = self
            .state()
            .put_stored_values(state_root_hash, stored_values)?;
        if keys_to_prune.is_empty() {
            return Ok(post_state_hash);
        }
        let prune_keys = keys_to_prune.iter().cloned().collect_vec();
        match self.prune_keys(post_state_hash, &prune_keys) {
            TriePruneResult::Pruned(post_state_hash) => Ok(post_state_hash),
            TriePruneResult::MissingKey => Err(GlobalStateError::FailedToPrune(prune_keys)),
            TriePruneResult::RootNotFound => Err(GlobalStateError::RootNotFound),
            TriePruneResult::Failure(gse) => Err(gse),
        }
    }

    /// Prune keys.
    fn prune_keys(&self, mut state_root_hash: Digest, keys: &[Key]) -> TriePruneResult {
        let scratch_trie_store = self.state().get_scratch_store();

        let mut txn = match scratch_trie_store.create_read_write_txn() {
            Ok(scratch) => scratch,
            Err(gse) => return TriePruneResult::Failure(gse),
        };

        for key in keys {
            let prune_results = prune::<Key, StoredValue, _, _, GlobalStateError>(
                &mut txn,
                &scratch_trie_store,
                &state_root_hash,
                key,
            );
            match prune_results {
                Ok(TriePruneResult::Pruned(new_root)) => {
                    state_root_hash = new_root;
                }
                Ok(TriePruneResult::MissingKey) => continue, // idempotent outcome
                Ok(other) => return other,
                Err(gse) => return TriePruneResult::Failure(gse),
            }
        }

        if let Err(gse) = txn.commit() {
            return TriePruneResult::Failure(gse);
        }

        if let Err(gse) = scratch_trie_store.write_root_to_db(state_root_hash) {
            TriePruneResult::Failure(gse)
        } else {
            TriePruneResult::Pruned(state_root_hash)
        }
    }
}

/// Creates prepopulated LMDB global state instance that stores data in a temporary directory. As
/// soon as the `TempDir` instance is dropped all the data stored will be removed from the disk as
/// well.
pub fn make_temporary_global_state(
    initial_data: impl IntoIterator<Item = (Key, StoredValue)>,
) -> (LmdbGlobalState, Digest, TempDir) {
    let tempdir = tempfile::tempdir().expect("should create tempdir");

    let lmdb_global_state = {
        let lmdb_environment = LmdbEnvironment::new(
            tempdir.path(),
            DEFAULT_MAX_DB_SIZE,
            DEFAULT_MAX_READERS,
            false,
        )
        .expect("should create lmdb environment");
        let lmdb_trie_store = LmdbTrieStore::new(&lmdb_environment, None, DatabaseFlags::default())
            .expect("should create lmdb trie store");
        LmdbGlobalState::empty(
            Arc::new(lmdb_environment),
            Arc::new(lmdb_trie_store),
            DEFAULT_MAX_QUERY_DEPTH,
            DEFAULT_ENABLE_ENTITY,
        )
        .expect("should create lmdb global state")
    };

    let mut root_hash = lmdb_global_state.empty_root_hash;

    let mut effects = Effects::new();

    for (key, stored_value) in initial_data {
        let transform = TransformV2::new(key.normalize(), TransformKindV2::Write(stored_value));
        effects.push(transform);
    }

    root_hash = lmdb_global_state
        .commit_effects(root_hash, effects)
        .expect("Creation of account should be a success.");

    (lmdb_global_state, root_hash, tempdir)
}

#[cfg(test)]
mod tests {
    use casper_types::{account::AccountHash, execution::TransformKindV2, CLValue, Digest};

    use crate::global_state::state::scratch::tests::TestPair;

    use super::*;

    fn create_test_pairs() -> Vec<(Key, StoredValue)> {
        vec![
            (
                Key::Account(AccountHash::new([1_u8; 32])),
                StoredValue::CLValue(CLValue::from_t(1_i32).unwrap()),
            ),
            (
                Key::Account(AccountHash::new([2_u8; 32])),
                StoredValue::CLValue(CLValue::from_t(2_i32).unwrap()),
            ),
        ]
    }

    fn create_test_pairs_updated() -> [TestPair; 3] {
        [
            TestPair {
                key: Key::Account(AccountHash::new([1u8; 32])),
                value: StoredValue::CLValue(CLValue::from_t("one".to_string()).unwrap()),
            },
            TestPair {
                key: Key::Account(AccountHash::new([2u8; 32])),
                value: StoredValue::CLValue(CLValue::from_t("two".to_string()).unwrap()),
            },
            TestPair {
                key: Key::Account(AccountHash::new([3u8; 32])),
                value: StoredValue::CLValue(CLValue::from_t(3_i32).unwrap()),
            },
        ]
    }

    #[test]
    fn reads_from_a_checkout_return_expected_values() {
        let test_pairs = create_test_pairs();
        let (state, root_hash, _tempdir) = make_temporary_global_state(test_pairs.clone());
        let checkout = state.checkout(root_hash).unwrap().unwrap();
        for (key, value) in test_pairs {
            assert_eq!(Some(value), checkout.read(&key).unwrap());
        }
    }

    #[test]
    fn put_tries_should_store_only_tries_with_all_children_present() {
        let (source, root_hash, _source_dir) = make_temporary_global_state(create_test_pairs());
        let (target, _, _target_dir) = make_temporary_global_state(vec![]);
        let raw_trie = |hash| {
            source
                .trie(TrieRequest::new(hash, None))
                .into_raw()
                .unwrap()
                .unwrap()
        };

        // All tries under the root, parents first.
        let mut hashes = vec![root_hash];
        let mut next = 0;
        while let Some(hash) = hashes.get(next).copied() {
            let bytes = raw_trie(hash).into_inner();
            let trie: Trie<Key, StoredValue> =
                casper_types::bytesrepr::deserialize_from_slice(&*bytes).unwrap();
            hashes.extend(trie.iter_children());
            next += 1;
        }
        assert!(hashes.len() > 2);
        let requests = |hashes: &[Digest]| -> Vec<_> {
            hashes
                .iter()
                .map(|hash| PutTrieRequest::new(raw_trie(*hash)))
                .collect()
        };

        // The root comes before its children, so it must be refused.
        let results = target.put_tries(requests(&hashes[..1]));
        assert!(matches!(
            results.as_slice(),
            [PutTrieResult::Failure(GlobalStateError::MissingTrieNodeChildren(hash, _, missing))]
                if *hash == root_hash && !missing.is_empty()
        ));
        assert!(target.checkout(root_hash).unwrap().is_none());

        // Children first: everything fits in one batch. A malformed trie only fails itself.
        hashes.reverse();
        let mut batch = requests(&hashes);
        batch.insert(0, PutTrieRequest::new(TrieRaw::new(vec![1, 255].into())));
        let results = target.put_tries(batch);
        assert!(matches!(results[0], PutTrieResult::Failure(_)));
        for (result, expected) in results[1..].iter().zip(&hashes) {
            assert!(matches!(result, PutTrieResult::Success { hash } if hash == expected));
        }
        let checkout = target.checkout(root_hash).unwrap().unwrap();
        for (key, value) in create_test_pairs() {
            assert_eq!(Some(value), checkout.read(&key).unwrap());
        }
    }

    #[test]
    fn checkout_fails_if_unknown_hash_is_given() {
        let (state, _, _tempdir) = make_temporary_global_state(create_test_pairs());
        let fake_hash: Digest = Digest::hash([1u8; 32]);
        let result = state.checkout(fake_hash).unwrap();
        assert!(result.is_none());
    }

    #[test]
    fn commit_updates_state() {
        let test_pairs_updated = create_test_pairs_updated();

        let (state, root_hash, _tempdir) = make_temporary_global_state(create_test_pairs());

        let effects = {
            let mut tmp = Effects::new();
            for TestPair { key, value } in &test_pairs_updated {
                let transform = TransformV2::new(*key, TransformKindV2::Write(value.clone()));
                tmp.push(transform);
            }
            tmp
        };

        let updated_hash = state.commit_effects(root_hash, effects).unwrap();

        let updated_checkout = state.checkout(updated_hash).unwrap().unwrap();

        for TestPair { key, value } in test_pairs_updated.iter().cloned() {
            assert_eq!(Some(value), updated_checkout.read(&key).unwrap());
        }
    }

    #[test]
    fn commit_updates_state_and_original_state_stays_intact() {
        let test_pairs_updated = create_test_pairs_updated();

        let (state, root_hash, _tempdir) = make_temporary_global_state(create_test_pairs());

        let effects = {
            let mut tmp = Effects::new();
            for TestPair { key, value } in &test_pairs_updated {
                let transform = TransformV2::new(*key, TransformKindV2::Write(value.clone()));
                tmp.push(transform);
            }
            tmp
        };

        let updated_hash = state.commit_effects(root_hash, effects).unwrap();

        let updated_checkout = state.checkout(updated_hash).unwrap().unwrap();
        for TestPair { key, value } in test_pairs_updated.iter().cloned() {
            assert_eq!(Some(value), updated_checkout.read(&key).unwrap());
        }

        let original_checkout = state.checkout(root_hash).unwrap().unwrap();
        for (key, value) in create_test_pairs().iter().cloned() {
            assert_eq!(Some(value), original_checkout.read(&key).unwrap());
        }
        assert_eq!(
            None,
            original_checkout.read(&test_pairs_updated[2].key).unwrap()
        );
    }
}
