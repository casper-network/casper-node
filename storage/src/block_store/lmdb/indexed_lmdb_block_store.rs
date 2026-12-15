use std::{
    borrow::Cow,
    collections::{btree_map, BTreeMap, BTreeSet, HashMap, HashSet},
    panic,
    sync::{
        atomic::{AtomicBool, AtomicUsize, Ordering},
        mpsc::{sync_channel, SyncSender},
    },
    thread,
};

use super::{
    lmdb_block_store::{LmdbBlockStore, MAX_TRANSACTIONS},
    lmdb_ext::LmdbExtError,
    temp_map::TempMap,
    DbTableId,
};
use datasize::DataSize;
use lmdb::{RoTransaction, RwTransaction, Transaction as LmdbTransaction};

use tracing::info;

use crate::block_store::{
    block_provider::{BlockStoreTransaction, DataReader, DataWriter},
    types::{
        ApprovalsHashes, BlockExecutionResults, BlockHashHeightAndEra, BlockHeight, BlockTransfers,
        LatestSwitchBlock, StateStore, StateStoreKey, Tip, TransactionFinalizedApprovals,
    },
    BlockStoreError, BlockStoreProvider, DbRawBytesSpec,
};
use casper_types::{
    execution::ExecutionResult, Approval, Block, BlockBody, BlockHash, BlockHeader,
    BlockSignatures, Digest, EraId, ProtocolVersion, Transaction, TransactionHash, Transfer,
};

/// The number of threads reading the block store while building the indices at startup.
/// Each thread holds one LMDB reader slot for the whole scan.
const INDEXING_WORKER_COUNT: usize = 8;

/// The number of blocks a worker sends to the index-building thread at a time.
const INDEXING_BATCH_SIZE: usize = 1024;

/// The number of distinct first bytes of a block hash. Each one is a separate unit of scanning
/// work.
const KEY_PREFIX_COUNT: usize = 256;

const _: () = assert!(INDEXING_WORKER_COUNT as u32 <= MAX_TRANSACTIONS);

/// Block headers with the hashes of the transactions in their blocks.
type IndexingBatch = Vec<(BlockHeader, Vec<TransactionHash>)>;

/// The indices of an [`IndexedLmdbBlockStore`].
struct BlockStoreIndices {
    block_height_index: BTreeMap<u64, BlockHash>,
    switch_block_era_id_index: BTreeMap<EraId, BlockHash>,
    transaction_hash_index: BTreeMap<TransactionHash, BlockHashHeightAndEra>,
}

/// The entries a hard reset needs to delete from the block store.
#[derive(Default)]
struct BlockStorePurge {
    block_hashes: HashSet<BlockHash>,
    block_body_hashes: HashSet<Digest>,
    transaction_hashes: HashSet<TransactionHash>,
}

/// Returns whether a block should survive the given hard reset, if any.
fn should_retain_block(
    block_header: &BlockHeader,
    hard_reset_to_start_of_era: Option<EraId>,
    protocol_version: ProtocolVersion,
) -> bool {
    match hard_reset_to_start_of_era {
        Some(invalid_era) => {
            // Retain blocks from eras before the hard reset era, and blocks after this era if they
            // are from the current protocol version (as otherwise a node restart would purge them
            // again, despite them being valid).
            block_header.era_id() < invalid_era
                || block_header.protocol_version() == protocol_version
        }
        None => true,
    }
}

/// Returns the hashes of all the transactions in `block_body`.
fn transaction_hashes(block_body: BlockBody) -> Vec<TransactionHash> {
    match block_body {
        BlockBody::V1(v1) => v1
            .deploy_and_transfer_hashes()
            .map(TransactionHash::from)
            .collect(),
        BlockBody::V2(v2) => v2.all_transactions().copied().collect(),
    }
}

/// Indexed lmdb block store.
#[derive(DataSize, Debug)]
pub struct IndexedLmdbBlockStore {
    /// Block store
    block_store: LmdbBlockStore,
    /// A map of block height to block ID.
    block_height_index: BTreeMap<u64, BlockHash>,
    /// A map of era ID to switch block ID.
    switch_block_era_id_index: BTreeMap<EraId, BlockHash>,
    /// A map of transaction hashes to hashes, heights and era IDs of blocks containing them.
    transaction_hash_index: BTreeMap<TransactionHash, BlockHashHeightAndEra>,
}

impl IndexedLmdbBlockStore {
    fn get_reader(&self) -> Result<IndexedLmdbBlockStoreReadTransaction<'_>, BlockStoreError> {
        let txn = self
            .block_store
            .env
            .begin_ro_txn()
            .map_err(|err| BlockStoreError::InternalStorage(Box::new(err)))?;
        Ok(IndexedLmdbBlockStoreReadTransaction {
            txn,
            block_store: self,
        })
    }

    /// Inserts the relevant entries to the index.
    ///
    /// If a duplicate entry is encountered, index is not updated and an error is returned.
    fn insert_to_transaction_index(
        transaction_hash_index: &mut BTreeMap<TransactionHash, BlockHashHeightAndEra>,
        block_hash: BlockHash,
        block_height: u64,
        era_id: EraId,
        transaction_hashes: Vec<TransactionHash>,
    ) -> Result<(), BlockStoreError> {
        if let Some(hash) = transaction_hashes.iter().find(|hash| {
            transaction_hash_index
                .get(hash)
                .is_some_and(|old_details| old_details.block_hash != block_hash)
        }) {
            return Err(BlockStoreError::DuplicateTransaction {
                transaction_hash: *hash,
                first: transaction_hash_index[hash].block_hash,
                second: block_hash,
            });
        }

        for hash in transaction_hashes {
            transaction_hash_index.insert(
                hash,
                BlockHashHeightAndEra::new(block_hash, block_height, era_id),
            );
        }

        Ok(())
    }

    /// Inserts the relevant entries to the two indices.
    ///
    /// If a duplicate entry is encountered, neither index is updated and an error is returned.
    pub(super) fn insert_to_block_header_indices(
        block_height_index: &mut BTreeMap<u64, BlockHash>,
        switch_block_era_id_index: &mut BTreeMap<EraId, BlockHash>,
        block_header: &BlockHeader,
    ) -> Result<(), BlockStoreError> {
        let block_hash = block_header.block_hash();
        if let Some(first) = block_height_index.get(&block_header.height()) {
            if *first != block_hash {
                return Err(BlockStoreError::DuplicateBlock {
                    height: block_header.height(),
                    first: *first,
                    second: block_hash,
                });
            }
        }

        if block_header.is_switch_block() {
            match switch_block_era_id_index.entry(block_header.era_id()) {
                btree_map::Entry::Vacant(entry) => {
                    let _ = entry.insert(block_hash);
                }
                btree_map::Entry::Occupied(entry) => {
                    if *entry.get() != block_hash {
                        return Err(BlockStoreError::DuplicateEraId {
                            era_id: block_header.era_id(),
                            first: *entry.get(),
                            second: block_hash,
                        });
                    }
                }
            }
        }

        let _ = block_height_index.insert(block_header.height(), block_hash);
        Ok(())
    }

    /// Builds the indices by scanning the block headers on `worker_count` threads, and works out
    /// what a hard reset needs to purge.
    ///
    /// Block hashes are effectively random, so splitting the databases by the first byte of the key
    /// gives each worker an even share of the work, whichever ranges it claims. The indices are
    /// built on the calling thread. Their contents don't depend on the order of insertion: a block
    /// stored in both databases produces identical entries, and conflicting blocks are rejected in
    /// either order. The same goes for the entries to purge.
    ///
    /// Blocks which don't survive the hard reset are left out of the indices. Nothing is deleted
    /// here: that's up to the caller.
    fn build_indices_in_parallel(
        block_store: &LmdbBlockStore,
        hard_reset_to_start_of_era: Option<EraId>,
        protocol_version: ProtocolVersion,
        worker_count: usize,
        batch_size: usize,
    ) -> Result<(BlockStoreIndices, BlockStorePurge), BlockStoreError> {
        let next_range = AtomicUsize::new(0);
        let stop = AtomicBool::new(false);
        let (sender, receiver) = sync_channel::<IndexingBatch>(2 * worker_count);

        thread::scope(|scope| {
            let workers: Vec<_> = (0..worker_count)
                .map(|_| {
                    let sender = sender.clone();
                    let (next_range, stop) = (&next_range, &stop);
                    scope.spawn(move || {
                        let result =
                            Self::scan_ranges(block_store, next_range, stop, sender, batch_size);
                        if result.is_err() {
                            stop.store(true, Ordering::Relaxed);
                        }
                        result
                    })
                })
                .collect();
            // The receiver below only finishes once every worker has dropped its sender.
            drop(sender);

            let mut indices = BlockStoreIndices {
                block_height_index: BTreeMap::new(),
                switch_block_era_id_index: BTreeMap::new(),
                transaction_hash_index: BTreeMap::new(),
            };
            let mut purged_block_hashes = HashSet::new();
            let mut purged_transaction_hashes = HashSet::new();
            // Map of all block body hashes, with their values representing whether to retain the
            // corresponding block bodies or not. A body shared with any retained block is retained.
            // Only a hard reset can purge a body, so this stays empty otherwise.
            let mut block_body_hashes: HashMap<Digest, bool> = HashMap::new();
            let mut index_result = Ok(());
            'receive: for batch in &receiver {
                for (block_header, transaction_hashes) in batch {
                    let retain = should_retain_block(
                        &block_header,
                        hard_reset_to_start_of_era,
                        protocol_version,
                    );
                    if hard_reset_to_start_of_era.is_some() {
                        let _ = block_body_hashes
                            .entry(*block_header.body_hash())
                            .and_modify(|retained| *retained = *retained || retain)
                            .or_insert(retain);
                    }
                    if !retain {
                        let _ = purged_block_hashes.insert(block_header.block_hash());
                        purged_transaction_hashes.extend(transaction_hashes);
                        continue;
                    }
                    index_result = Self::insert_to_block_header_indices(
                        &mut indices.block_height_index,
                        &mut indices.switch_block_era_id_index,
                        &block_header,
                    )
                    .and_then(|_| {
                        Self::insert_to_transaction_index(
                            &mut indices.transaction_hash_index,
                            block_header.block_hash(),
                            block_header.height(),
                            block_header.era_id(),
                            transaction_hashes,
                        )
                    });
                    if index_result.is_err() {
                        break 'receive;
                    }
                }
            }
            // Unblocks any workers waiting to send, if indexing stopped early.
            drop(receiver);

            let mut worker_result = Ok(());
            for worker in workers {
                let result = worker
                    .join()
                    .unwrap_or_else(|panic_payload| panic::resume_unwind(panic_payload));
                worker_result = worker_result.and(result);
            }
            index_result.and(worker_result)?;
            let purge = BlockStorePurge {
                block_hashes: purged_block_hashes,
                block_body_hashes: block_body_hashes
                    .into_iter()
                    .filter_map(|(body_hash, retain)| (!retain).then_some(body_hash))
                    .collect(),
                transaction_hashes: purged_transaction_hashes,
            };
            Ok((indices, purge))
        })
    }

    /// Claims ranges of block headers until none remain, sending each header to `sender` along with
    /// the hashes of the transactions in its block.
    fn scan_ranges(
        block_store: &LmdbBlockStore,
        next_range: &AtomicUsize,
        stop: &AtomicBool,
        sender: SyncSender<IndexingBatch>,
        batch_size: usize,
    ) -> Result<(), BlockStoreError> {
        let txn = block_store
            .env
            .begin_ro_txn()
            .map_err(|err| BlockStoreError::InternalStorage(Box::new(err)))?;
        let mut batch = Vec::with_capacity(batch_size);
        let mut visit_header = |block_header: BlockHeader| -> Result<(), BlockStoreError> {
            // Computes and caches the block hash here rather than on the index-building thread.
            let _ = block_header.block_hash();
            let maybe_block_body = block_store
                .block_body_dbs
                .get(&txn, block_header.body_hash())
                .map_err(|err| BlockStoreError::InternalStorage(Box::new(err)))?;
            let hashes = maybe_block_body.map(transaction_hashes).unwrap_or_default();
            batch.push((block_header, hashes));
            if batch.len() >= batch_size {
                let full_batch = std::mem::replace(&mut batch, Vec::with_capacity(batch_size));
                if sender.send(full_batch).is_err() {
                    // The receiver has gone because indexing failed: there's no point continuing.
                    stop.store(true, Ordering::Relaxed);
                }
            }
            Ok(())
        };

        while !stop.load(Ordering::Relaxed) {
            let range = next_range.fetch_add(1, Ordering::Relaxed);
            if range < KEY_PREFIX_COUNT {
                block_store
                    .block_header_dbs
                    .for_each_value_in_current_with_key_prefix(
                        &txn,
                        range as u8,
                        &mut visit_header,
                    )?;
            } else if range < 2 * KEY_PREFIX_COUNT {
                block_store
                    .block_header_dbs
                    .for_each_value_in_legacy_with_key_prefix(
                        &txn,
                        (range - KEY_PREFIX_COUNT) as u8,
                        &mut visit_header,
                    )?;
            } else {
                break;
            }
        }

        if !batch.is_empty() {
            // A send error means indexing already failed, and that error is reported instead.
            let _ = sender.send(batch);
        }
        Ok(())
    }

    /// Ctor.
    pub fn new(
        block_store: LmdbBlockStore,
        hard_reset_to_start_of_era: Option<EraId>,
        protocol_version: ProtocolVersion,
    ) -> Result<IndexedLmdbBlockStore, BlockStoreError> {
        // We now need to restore the block-height index. Log messages allow timing here.
        info!("indexing block store");

        let (indices, purge) = Self::build_indices_in_parallel(
            &block_store,
            hard_reset_to_start_of_era,
            protocol_version,
            INDEXING_WORKER_COUNT,
            INDEXING_BATCH_SIZE,
        )?;
        info!("block store reindexing complete");

        if hard_reset_to_start_of_era.is_some() {
            // A single transaction, so that a crash can't leave a block partly deleted: the next
            // startup sees it either intact or gone, with or without a hard reset. Dropping the
            // transaction on an error aborts it.
            let mut txn = block_store
                .env
                .begin_rw_txn()
                .map_err(|err| BlockStoreError::InternalStorage(Box::new(err)))?;
            delete_purged_entries(&block_store, &mut txn, &purge)?;
            txn.commit()
                .map_err(|err| BlockStoreError::InternalStorage(Box::new(err)))?;
            info!("block store purge complete");
        }

        let BlockStoreIndices {
            block_height_index,
            switch_block_era_id_index,
            transaction_hash_index,
        } = indices;
        Ok(Self {
            block_store,
            block_height_index,
            switch_block_era_id_index,
            transaction_hash_index,
        })
    }
}

/// Deletes the entries found by a hard reset from all the databases they're stored in.
///
/// Nothing is deleted until `txn` is committed.
fn delete_purged_entries(
    block_store: &LmdbBlockStore,
    txn: &mut RwTransaction,
    purge: &BlockStorePurge,
) -> Result<(), BlockStoreError> {
    let storage_error = |err: LmdbExtError| BlockStoreError::InternalStorage(Box::new(err));
    info!(
        block_count = purge.block_hashes.len(),
        block_body_count = purge.block_body_hashes.len(),
        exec_results_count = purge.transaction_hashes.len(),
        "purging block store"
    );
    for transaction_hash in &purge.transaction_hashes {
        block_store
            .execution_result_dbs
            .delete(txn, transaction_hash)
            .map_err(storage_error)?;
    }
    for block_hash in &purge.block_hashes {
        block_store
            .block_metadata_dbs
            .delete(txn, block_hash)
            .map_err(storage_error)?;
        block_store
            .block_header_dbs
            .delete(txn, block_hash)
            .map_err(storage_error)?;
    }
    for block_body_hash in &purge.block_body_hashes {
        block_store
            .block_body_dbs
            .delete(txn, block_body_hash)
            .map_err(storage_error)?;
    }
    Ok(())
}

pub struct IndexedLmdbBlockStoreRWTransaction<'t> {
    txn: RwTransaction<'t>,
    block_store: &'t LmdbBlockStore,
    block_height_index: TempMap<'t, u64, BlockHash>,
    switch_block_era_id_index: TempMap<'t, EraId, BlockHash>,
    transaction_hash_index: TempMap<'t, TransactionHash, BlockHashHeightAndEra>,
}

impl IndexedLmdbBlockStoreRWTransaction<'_> {
    /// Check if the block height index can be updated.
    fn should_update_block_height_index(
        &self,
        block_height: u64,
        block_hash: &BlockHash,
    ) -> Result<bool, BlockStoreError> {
        if let Some(first) = self.block_height_index.get(&block_height) {
            // There is a block in the index at this height
            if first != *block_hash {
                Err(BlockStoreError::DuplicateBlock {
                    height: block_height,
                    first,
                    second: *block_hash,
                })
            } else {
                // Same value already in index, no need to update it.
                Ok(false)
            }
        } else {
            // Value not in index, update.
            Ok(true)
        }
    }

    /// Check if the switch block index can be updated.
    fn should_update_switch_block_index(
        &self,
        block_header: &BlockHeader,
    ) -> Result<bool, BlockStoreError> {
        if block_header.is_switch_block() {
            let era_id = block_header.era_id();
            if let Some(entry) = self.switch_block_era_id_index.get(&era_id) {
                let block_hash = block_header.block_hash();
                if entry != block_hash {
                    Err(BlockStoreError::DuplicateEraId {
                        era_id,
                        first: entry,
                        second: block_hash,
                    })
                } else {
                    // already in index, no need to update.
                    Ok(false)
                }
            } else {
                // not in the index, update.
                Ok(true)
            }
        } else {
            // not a switch block.
            Ok(false)
        }
    }

    // Check if the transaction hash index can be updated.
    fn should_update_transaction_hash_index(
        &self,
        transaction_hashes: &[TransactionHash],
        block_hash: &BlockHash,
    ) -> Result<bool, BlockStoreError> {
        if let Some(hash) = transaction_hashes.iter().find(|hash| {
            self.transaction_hash_index
                .get(hash)
                .is_some_and(|old_details| old_details.block_hash != *block_hash)
        }) {
            return Err(BlockStoreError::DuplicateTransaction {
                transaction_hash: *hash,
                first: self.transaction_hash_index.get(hash).unwrap().block_hash,
                second: *block_hash,
            });
        }
        Ok(true)
    }
}

pub struct IndexedLmdbBlockStoreReadTransaction<'t> {
    txn: RoTransaction<'t>,
    block_store: &'t IndexedLmdbBlockStore,
}

enum LmdbBlockStoreIndex {
    BlockHeight(IndexPosition<u64>),
    SwitchBlockEraId(IndexPosition<EraId>),
}

enum IndexPosition<K> {
    Tip,
    Key(K),
}

enum DataType {
    Block,
    BlockHeader,
    ApprovalsHashes,
    BlockSignatures,
}

impl IndexedLmdbBlockStoreReadTransaction<'_> {
    fn block_hash_from_index(&self, index: LmdbBlockStoreIndex) -> Option<&BlockHash> {
        match index {
            LmdbBlockStoreIndex::BlockHeight(position) => match position {
                IndexPosition::Tip => self.block_store.block_height_index.values().last(),
                IndexPosition::Key(height) => self.block_store.block_height_index.get(&height),
            },
            LmdbBlockStoreIndex::SwitchBlockEraId(position) => match position {
                IndexPosition::Tip => self.block_store.switch_block_era_id_index.values().last(),
                IndexPosition::Key(era_id) => {
                    self.block_store.switch_block_era_id_index.get(&era_id)
                }
            },
        }
    }

    fn read_block_indexed(
        &self,
        index: LmdbBlockStoreIndex,
    ) -> Result<Option<Block>, BlockStoreError> {
        self.block_hash_from_index(index)
            .and_then(|block_hash| {
                self.block_store
                    .block_store
                    .get_single_block(&self.txn, block_hash)
                    .transpose()
            })
            .transpose()
    }

    fn read_block_header_indexed(
        &self,
        index: LmdbBlockStoreIndex,
    ) -> Result<Option<BlockHeader>, BlockStoreError> {
        self.block_hash_from_index(index)
            .and_then(|block_hash| {
                self.block_store
                    .block_store
                    .get_single_block_header(&self.txn, block_hash)
                    .transpose()
            })
            .transpose()
    }

    fn read_block_signatures_indexed(
        &self,
        index: LmdbBlockStoreIndex,
    ) -> Result<Option<BlockSignatures>, BlockStoreError> {
        self.block_hash_from_index(index)
            .and_then(|block_hash| {
                self.block_store
                    .block_store
                    .get_block_signatures(&self.txn, block_hash)
                    .transpose()
            })
            .transpose()
    }

    fn read_approvals_hashes_indexed(
        &self,
        index: LmdbBlockStoreIndex,
    ) -> Result<Option<ApprovalsHashes>, BlockStoreError> {
        self.block_hash_from_index(index)
            .and_then(|block_hash| {
                self.block_store
                    .block_store
                    .read_approvals_hashes(&self.txn, block_hash)
                    .transpose()
            })
            .transpose()
    }

    fn contains_data_indexed(
        &self,
        index: LmdbBlockStoreIndex,
        data_type: DataType,
    ) -> Result<bool, BlockStoreError> {
        self.block_hash_from_index(index)
            .map_or(Ok(false), |block_hash| match data_type {
                DataType::Block => self
                    .block_store
                    .block_store
                    .block_exists(&self.txn, block_hash),
                DataType::BlockHeader => self
                    .block_store
                    .block_store
                    .block_header_exists(&self.txn, block_hash),
                DataType::ApprovalsHashes => self
                    .block_store
                    .block_store
                    .approvals_hashes_exist(&self.txn, block_hash),
                DataType::BlockSignatures => self
                    .block_store
                    .block_store
                    .block_signatures_exist(&self.txn, block_hash),
            })
    }

    pub fn get_switch_block_height(&self, era_id: EraId) -> Result<Option<u64>, BlockStoreError> {
        let index = LmdbBlockStoreIndex::SwitchBlockEraId(IndexPosition::Key(era_id));
        match self.block_hash_from_index(index) {
            Some(block_hash) => {
                let maybe_header: Option<BlockHeader> = self.read(*block_hash)?;
                Ok(maybe_header.map(|header| header.height()))
            }
            None => Ok(None),
        }
    }
}

impl BlockStoreTransaction for IndexedLmdbBlockStoreReadTransaction<'_> {
    fn commit(self) -> Result<(), BlockStoreError> {
        Ok(())
    }

    fn rollback(self) {
        self.txn.abort();
    }
}

impl BlockStoreTransaction for IndexedLmdbBlockStoreRWTransaction<'_> {
    fn commit(self) -> Result<(), BlockStoreError> {
        self.txn
            .commit()
            .map_err(|e| BlockStoreError::InternalStorage(Box::new(LmdbExtError::from(e))))?;

        self.block_height_index.commit();
        self.switch_block_era_id_index.commit();
        self.transaction_hash_index.commit();
        Ok(())
    }

    fn rollback(self) {
        self.txn.abort();
    }
}

impl BlockStoreProvider for IndexedLmdbBlockStore {
    type Reader<'t> = IndexedLmdbBlockStoreReadTransaction<'t>;
    type ReaderWriter<'t> = IndexedLmdbBlockStoreRWTransaction<'t>;

    fn checkout_ro(&self) -> Result<Self::Reader<'_>, BlockStoreError> {
        self.get_reader()
    }

    fn checkout_rw(&mut self) -> Result<Self::ReaderWriter<'_>, BlockStoreError> {
        let txn = self
            .block_store
            .env
            .begin_rw_txn()
            .map_err(|err| BlockStoreError::InternalStorage(Box::new(err)))?;

        Ok(IndexedLmdbBlockStoreRWTransaction {
            txn,
            block_store: &self.block_store,
            block_height_index: TempMap::new(&mut self.block_height_index),
            switch_block_era_id_index: TempMap::new(&mut self.switch_block_era_id_index),
            transaction_hash_index: TempMap::new(&mut self.transaction_hash_index),
        })
    }
}

impl DataReader<BlockHash, Block> for IndexedLmdbBlockStoreReadTransaction<'_> {
    fn read(&self, key: BlockHash) -> Result<Option<Block>, BlockStoreError> {
        self.block_store
            .block_store
            .get_single_block(&self.txn, &key)
    }

    fn exists(&self, key: BlockHash) -> Result<bool, BlockStoreError> {
        self.block_store.block_store.block_exists(&self.txn, &key)
    }
}

impl DataReader<BlockHash, BlockHeader> for IndexedLmdbBlockStoreReadTransaction<'_> {
    fn read(&self, key: BlockHash) -> Result<Option<BlockHeader>, BlockStoreError> {
        self.block_store
            .block_store
            .get_single_block_header(&self.txn, &key)
    }

    fn exists(&self, key: BlockHash) -> Result<bool, BlockStoreError> {
        self.block_store
            .block_store
            .block_header_exists(&self.txn, &key)
    }
}

impl DataReader<BlockHash, ApprovalsHashes> for IndexedLmdbBlockStoreReadTransaction<'_> {
    fn read(&self, key: BlockHash) -> Result<Option<ApprovalsHashes>, BlockStoreError> {
        self.block_store
            .block_store
            .read_approvals_hashes(&self.txn, &key)
    }

    fn exists(&self, key: BlockHash) -> Result<bool, BlockStoreError> {
        self.block_store
            .block_store
            .block_header_exists(&self.txn, &key)
    }
}

impl DataReader<BlockHash, BlockSignatures> for IndexedLmdbBlockStoreReadTransaction<'_> {
    fn read(&self, key: BlockHash) -> Result<Option<BlockSignatures>, BlockStoreError> {
        self.block_store
            .block_store
            .get_block_signatures(&self.txn, &key)
    }

    fn exists(&self, key: BlockHash) -> Result<bool, BlockStoreError> {
        self.block_store
            .block_store
            .block_signatures_exist(&self.txn, &key)
    }
}

impl DataReader<BlockHeight, Block> for IndexedLmdbBlockStoreReadTransaction<'_> {
    fn read(&self, key: BlockHeight) -> Result<Option<Block>, BlockStoreError> {
        self.read_block_indexed(LmdbBlockStoreIndex::BlockHeight(IndexPosition::Key(key)))
    }

    fn exists(&self, key: BlockHeight) -> Result<bool, BlockStoreError> {
        self.contains_data_indexed(
            LmdbBlockStoreIndex::BlockHeight(IndexPosition::Key(key)),
            DataType::Block,
        )
    }
}

impl DataReader<BlockHeight, BlockHeader> for IndexedLmdbBlockStoreReadTransaction<'_> {
    fn read(&self, key: BlockHeight) -> Result<Option<BlockHeader>, BlockStoreError> {
        self.read_block_header_indexed(LmdbBlockStoreIndex::BlockHeight(IndexPosition::Key(key)))
    }

    fn exists(&self, key: BlockHeight) -> Result<bool, BlockStoreError> {
        self.contains_data_indexed(
            LmdbBlockStoreIndex::BlockHeight(IndexPosition::Key(key)),
            DataType::BlockHeader,
        )
    }
}

impl DataReader<BlockHeight, ApprovalsHashes> for IndexedLmdbBlockStoreReadTransaction<'_> {
    fn read(&self, key: BlockHeight) -> Result<Option<ApprovalsHashes>, BlockStoreError> {
        self.read_approvals_hashes_indexed(LmdbBlockStoreIndex::BlockHeight(IndexPosition::Key(
            key,
        )))
    }

    fn exists(&self, key: BlockHeight) -> Result<bool, BlockStoreError> {
        self.contains_data_indexed(
            LmdbBlockStoreIndex::BlockHeight(IndexPosition::Key(key)),
            DataType::ApprovalsHashes,
        )
    }
}

impl DataReader<BlockHeight, BlockSignatures> for IndexedLmdbBlockStoreReadTransaction<'_> {
    fn read(&self, key: BlockHeight) -> Result<Option<BlockSignatures>, BlockStoreError> {
        self.read_block_signatures_indexed(LmdbBlockStoreIndex::BlockHeight(IndexPosition::Key(
            key,
        )))
    }

    fn exists(&self, key: BlockHeight) -> Result<bool, BlockStoreError> {
        self.contains_data_indexed(
            LmdbBlockStoreIndex::BlockHeight(IndexPosition::Key(key)),
            DataType::BlockSignatures,
        )
    }
}

/// Retrieves single switch block by era ID by looking it up in the index and returning it.
impl DataReader<EraId, Block> for IndexedLmdbBlockStoreReadTransaction<'_> {
    fn read(&self, key: EraId) -> Result<Option<Block>, BlockStoreError> {
        self.read_block_indexed(LmdbBlockStoreIndex::SwitchBlockEraId(IndexPosition::Key(
            key,
        )))
    }

    fn exists(&self, key: EraId) -> Result<bool, BlockStoreError> {
        self.contains_data_indexed(
            LmdbBlockStoreIndex::SwitchBlockEraId(IndexPosition::Key(key)),
            DataType::Block,
        )
    }
}

/// Retrieves single switch block header by era ID by looking it up in the index and returning
/// it.
impl DataReader<EraId, BlockHeader> for IndexedLmdbBlockStoreReadTransaction<'_> {
    fn read(&self, key: EraId) -> Result<Option<BlockHeader>, BlockStoreError> {
        self.read_block_header_indexed(LmdbBlockStoreIndex::SwitchBlockEraId(IndexPosition::Key(
            key,
        )))
    }

    fn exists(&self, key: EraId) -> Result<bool, BlockStoreError> {
        self.contains_data_indexed(
            LmdbBlockStoreIndex::SwitchBlockEraId(IndexPosition::Key(key)),
            DataType::BlockHeader,
        )
    }
}

impl DataReader<EraId, ApprovalsHashes> for IndexedLmdbBlockStoreReadTransaction<'_> {
    fn read(&self, key: EraId) -> Result<Option<ApprovalsHashes>, BlockStoreError> {
        self.read_approvals_hashes_indexed(LmdbBlockStoreIndex::SwitchBlockEraId(
            IndexPosition::Key(key),
        ))
    }

    fn exists(&self, key: EraId) -> Result<bool, BlockStoreError> {
        self.contains_data_indexed(
            LmdbBlockStoreIndex::SwitchBlockEraId(IndexPosition::Key(key)),
            DataType::ApprovalsHashes,
        )
    }
}

impl DataReader<EraId, BlockSignatures> for IndexedLmdbBlockStoreReadTransaction<'_> {
    fn read(&self, key: EraId) -> Result<Option<BlockSignatures>, BlockStoreError> {
        self.read_block_signatures_indexed(LmdbBlockStoreIndex::SwitchBlockEraId(
            IndexPosition::Key(key),
        ))
    }

    fn exists(&self, key: EraId) -> Result<bool, BlockStoreError> {
        self.contains_data_indexed(
            LmdbBlockStoreIndex::SwitchBlockEraId(IndexPosition::Key(key)),
            DataType::BlockSignatures,
        )
    }
}

impl DataReader<Tip, BlockHeader> for IndexedLmdbBlockStoreReadTransaction<'_> {
    fn read(&self, _key: Tip) -> Result<Option<BlockHeader>, BlockStoreError> {
        self.read_block_header_indexed(LmdbBlockStoreIndex::BlockHeight(IndexPosition::Tip))
    }

    fn exists(&self, _key: Tip) -> Result<bool, BlockStoreError> {
        self.contains_data_indexed(
            LmdbBlockStoreIndex::BlockHeight(IndexPosition::Tip),
            DataType::BlockHeader,
        )
    }
}

impl DataReader<Tip, Block> for IndexedLmdbBlockStoreReadTransaction<'_> {
    fn read(&self, _key: Tip) -> Result<Option<Block>, BlockStoreError> {
        self.read_block_indexed(LmdbBlockStoreIndex::BlockHeight(IndexPosition::Tip))
    }

    fn exists(&self, _key: Tip) -> Result<bool, BlockStoreError> {
        self.contains_data_indexed(
            LmdbBlockStoreIndex::BlockHeight(IndexPosition::Tip),
            DataType::Block,
        )
    }
}

impl DataReader<LatestSwitchBlock, BlockHeader> for IndexedLmdbBlockStoreReadTransaction<'_> {
    fn read(&self, _key: LatestSwitchBlock) -> Result<Option<BlockHeader>, BlockStoreError> {
        self.read_block_header_indexed(LmdbBlockStoreIndex::SwitchBlockEraId(IndexPosition::Tip))
    }

    fn exists(&self, _key: LatestSwitchBlock) -> Result<bool, BlockStoreError> {
        self.contains_data_indexed(
            LmdbBlockStoreIndex::SwitchBlockEraId(IndexPosition::Tip),
            DataType::BlockHeader,
        )
    }
}

impl DataReader<TransactionHash, BlockHashHeightAndEra>
    for IndexedLmdbBlockStoreReadTransaction<'_>
{
    fn read(&self, key: TransactionHash) -> Result<Option<BlockHashHeightAndEra>, BlockStoreError> {
        Ok(self.block_store.transaction_hash_index.get(&key).copied())
    }

    fn exists(&self, key: TransactionHash) -> Result<bool, BlockStoreError> {
        Ok(self.block_store.transaction_hash_index.contains_key(&key))
    }
}

impl DataReader<TransactionHash, Transaction> for IndexedLmdbBlockStoreReadTransaction<'_> {
    fn read(&self, key: TransactionHash) -> Result<Option<Transaction>, BlockStoreError> {
        self.block_store
            .block_store
            .transaction_dbs
            .get(&self.txn, &key)
            .map_err(|err| BlockStoreError::InternalStorage(Box::new(err)))
    }

    fn exists(&self, key: TransactionHash) -> Result<bool, BlockStoreError> {
        self.block_store
            .block_store
            .transaction_exists(&self.txn, &key)
    }
}

impl DataReader<TransactionHash, BTreeSet<Approval>> for IndexedLmdbBlockStoreReadTransaction<'_> {
    fn read(&self, key: TransactionHash) -> Result<Option<BTreeSet<Approval>>, BlockStoreError> {
        self.block_store
            .block_store
            .finalized_transaction_approvals_dbs
            .get(&self.txn, &key)
            .map_err(|err| BlockStoreError::InternalStorage(Box::new(err)))
    }

    fn exists(&self, key: TransactionHash) -> Result<bool, BlockStoreError> {
        self.block_store
            .block_store
            .finalized_transaction_approvals_dbs
            .exists(&self.txn, &key)
            .map_err(|err| BlockStoreError::InternalStorage(Box::new(err)))
    }
}

impl DataReader<TransactionHash, ExecutionResult> for IndexedLmdbBlockStoreReadTransaction<'_> {
    fn read(&self, key: TransactionHash) -> Result<Option<ExecutionResult>, BlockStoreError> {
        self.block_store
            .block_store
            .execution_result_dbs
            .get(&self.txn, &key)
            .map_err(|err| BlockStoreError::InternalStorage(Box::new(err)))
    }

    fn exists(&self, key: TransactionHash) -> Result<bool, BlockStoreError> {
        self.block_store
            .block_store
            .execution_result_dbs
            .exists(&self.txn, &key)
            .map_err(|err| BlockStoreError::InternalStorage(Box::new(err)))
    }
}

impl DataReader<StateStoreKey, Vec<u8>> for IndexedLmdbBlockStoreReadTransaction<'_> {
    fn read(&self, StateStoreKey(key): StateStoreKey) -> Result<Option<Vec<u8>>, BlockStoreError> {
        self.block_store
            .block_store
            .read_state_store(&self.txn, &key)
    }

    fn exists(&self, StateStoreKey(key): StateStoreKey) -> Result<bool, BlockStoreError> {
        self.block_store
            .block_store
            .state_store_key_exists(&self.txn, &key)
    }
}

impl DataReader<(DbTableId, Vec<u8>), DbRawBytesSpec> for IndexedLmdbBlockStoreReadTransaction<'_> {
    fn read(
        &self,
        (id, key): (DbTableId, Vec<u8>),
    ) -> Result<Option<DbRawBytesSpec>, BlockStoreError> {
        if key.is_empty() {
            return Ok(None);
        }
        let store = &self.block_store.block_store;
        let res = match id {
            DbTableId::BlockHeader => store.block_header_dbs.get_raw(&self.txn, &key),
            DbTableId::BlockBody => store.block_body_dbs.get_raw(&self.txn, &key),
            DbTableId::ApprovalsHashes => store.approvals_hashes_dbs.get_raw(&self.txn, &key),
            DbTableId::BlockMetadata => store.block_metadata_dbs.get_raw(&self.txn, &key),
            DbTableId::Transaction => store.transaction_dbs.get_raw(&self.txn, &key),
            DbTableId::ExecutionResult => store.execution_result_dbs.get_raw(&self.txn, &key),
            DbTableId::Transfer => store.transfer_dbs.get_raw(&self.txn, &key),
            DbTableId::FinalizedTransactionApprovals => store
                .finalized_transaction_approvals_dbs
                .get_raw(&self.txn, &key),
        };
        res.map_err(|err| BlockStoreError::InternalStorage(Box::new(err)))
    }

    fn exists(&self, key: (DbTableId, Vec<u8>)) -> Result<bool, BlockStoreError> {
        self.read(key).map(|res| res.is_some())
    }
}

impl DataWriter<BlockHash, Block> for IndexedLmdbBlockStoreRWTransaction<'_> {
    /// Writes a block to storage.
    ///
    /// Returns `Ok(true)` if the block has been successfully written, `Ok(false)` if a part of it
    /// couldn't be written because it already existed, and `Err(_)` if there was an error.
    fn write(&mut self, data: &Block) -> Result<BlockHash, BlockStoreError> {
        let block_header = data.clone_header();
        let block_hash = data.hash();
        let block_height = data.height();
        let era_id = data.era_id();
        let transaction_hashes: Vec<TransactionHash> = match &data {
            Block::V1(v1) => v1
                .deploy_and_transfer_hashes()
                .map(TransactionHash::from)
                .collect(),
            Block::V2(v2) => v2.all_transactions().copied().collect(),
        };

        let update_height_index =
            self.should_update_block_height_index(block_height, block_hash)?;
        let update_switch_block_index = self.should_update_switch_block_index(&block_header)?;
        let update_transaction_hash_index =
            self.should_update_transaction_hash_index(&transaction_hashes, block_hash)?;

        let key = self.block_store.write_block(&mut self.txn, data)?;

        if update_height_index {
            self.block_height_index.insert(block_height, *block_hash);
        }

        if update_switch_block_index {
            self.switch_block_era_id_index.insert(era_id, *block_hash);
        }

        if update_transaction_hash_index {
            for hash in transaction_hashes {
                self.transaction_hash_index.insert(
                    hash,
                    BlockHashHeightAndEra::new(*block_hash, block_height, era_id),
                );
            }
        }

        Ok(key)
    }

    fn delete(&mut self, key: BlockHash) -> Result<(), BlockStoreError> {
        let maybe_block = self.block_store.get_single_block(&self.txn, &key)?;

        if let Some(block) = maybe_block {
            let transaction_hashes: Vec<TransactionHash> = match &block {
                Block::V1(v1) => v1
                    .deploy_and_transfer_hashes()
                    .map(TransactionHash::from)
                    .collect(),
                Block::V2(v2) => v2.all_transactions().copied().collect(),
            };

            self.block_store.delete_block_header(&mut self.txn, &key)?;

            /*
            TODO: currently we don't delete the block body since other blocks may reference it.
            self.block_store
                .delete_block_body(&mut self.txn, block.body_hash())?;
            */

            self.block_height_index.remove(block.height());

            if block.is_switch_block() {
                self.switch_block_era_id_index.remove(block.era_id());
            }

            for hash in transaction_hashes {
                self.transaction_hash_index.remove(hash);
            }

            self.block_store
                .delete_finality_signatures(&mut self.txn, &key)?;
        }
        Ok(())
    }
}

impl DataWriter<BlockHash, ApprovalsHashes> for IndexedLmdbBlockStoreRWTransaction<'_> {
    fn write(&mut self, data: &ApprovalsHashes) -> Result<BlockHash, BlockStoreError> {
        self.block_store.write_approvals_hashes(&mut self.txn, data)
    }

    fn delete(&mut self, key: BlockHash) -> Result<(), BlockStoreError> {
        self.block_store
            .delete_approvals_hashes(&mut self.txn, &key)
    }
}

impl DataWriter<BlockHash, BlockSignatures> for IndexedLmdbBlockStoreRWTransaction<'_> {
    fn write(&mut self, data: &BlockSignatures) -> Result<BlockHash, BlockStoreError> {
        self.block_store
            .write_finality_signatures(&mut self.txn, data)
    }

    fn delete(&mut self, key: BlockHash) -> Result<(), BlockStoreError> {
        self.block_store
            .delete_finality_signatures(&mut self.txn, &key)
    }
}

impl DataWriter<BlockHash, BlockHeader> for IndexedLmdbBlockStoreRWTransaction<'_> {
    fn write(&mut self, data: &BlockHeader) -> Result<BlockHash, BlockStoreError> {
        let block_hash = data.block_hash();
        let block_height = data.height();
        let era_id = data.era_id();

        let update_height_index =
            self.should_update_block_height_index(block_height, &block_hash)?;
        let update_switch_block_index = self.should_update_switch_block_index(data)?;

        let key = self.block_store.write_block_header(&mut self.txn, data)?;

        if update_height_index {
            self.block_height_index.insert(block_height, block_hash);
        }

        if update_switch_block_index {
            self.switch_block_era_id_index.insert(era_id, block_hash);
        }

        Ok(key)
    }

    fn delete(&mut self, key: BlockHash) -> Result<(), BlockStoreError> {
        let maybe_block_header = self.block_store.get_single_block_header(&self.txn, &key)?;

        if let Some(block_header) = maybe_block_header {
            self.block_store.delete_block_header(&mut self.txn, &key)?;

            if block_header.is_switch_block() {
                self.switch_block_era_id_index.remove(block_header.era_id());
            }

            self.block_height_index.remove(block_header.height());
        }
        Ok(())
    }
}

impl DataWriter<TransactionHash, Transaction> for IndexedLmdbBlockStoreRWTransaction<'_> {
    fn write(&mut self, data: &Transaction) -> Result<TransactionHash, BlockStoreError> {
        self.block_store.write_transaction(&mut self.txn, data)
    }

    fn delete(&mut self, key: TransactionHash) -> Result<(), BlockStoreError> {
        self.block_store.delete_transaction(&mut self.txn, &key)
    }
}

impl DataWriter<TransactionHash, TransactionFinalizedApprovals>
    for IndexedLmdbBlockStoreRWTransaction<'_>
{
    fn write(
        &mut self,
        data: &TransactionFinalizedApprovals,
    ) -> Result<TransactionHash, BlockStoreError> {
        self.block_store
            .finalized_transaction_approvals_dbs
            .put(
                &mut self.txn,
                &data.transaction_hash,
                &data.finalized_approvals,
                true,
            )
            .map(|_| data.transaction_hash)
            .map_err(|err| BlockStoreError::InternalStorage(Box::new(err)))
    }

    fn delete(&mut self, key: TransactionHash) -> Result<(), BlockStoreError> {
        self.block_store
            .finalized_transaction_approvals_dbs
            .delete(&mut self.txn, &key)
            .map_err(|err| BlockStoreError::InternalStorage(Box::new(err)))
    }
}

impl DataWriter<BlockHashHeightAndEra, BlockExecutionResults>
    for IndexedLmdbBlockStoreRWTransaction<'_>
{
    fn write(
        &mut self,
        data: &BlockExecutionResults,
    ) -> Result<BlockHashHeightAndEra, BlockStoreError> {
        let transaction_hashes: Vec<TransactionHash> = data.exec_results.keys().copied().collect();
        let block_hash = data.block_info.block_hash;
        let block_height = data.block_info.block_height;
        let era_id = data.block_info.era_id;

        let update_transaction_hash_index =
            self.should_update_transaction_hash_index(&transaction_hashes, &block_hash)?;

        let _ = self.block_store.write_execution_results(
            &mut self.txn,
            &block_hash,
            data.exec_results.clone(),
        )?;

        if update_transaction_hash_index {
            for hash in transaction_hashes {
                self.transaction_hash_index.insert(
                    hash,
                    BlockHashHeightAndEra::new(block_hash, block_height, era_id),
                );
            }
        }

        Ok(data.block_info)
    }

    fn delete(&mut self, _key: BlockHashHeightAndEra) -> Result<(), BlockStoreError> {
        Err(BlockStoreError::UnsupportedOperation)
    }
}

impl DataWriter<BlockHash, BlockTransfers> for IndexedLmdbBlockStoreRWTransaction<'_> {
    fn write(&mut self, data: &BlockTransfers) -> Result<BlockHash, BlockStoreError> {
        self.block_store
            .write_transfers(&mut self.txn, &data.block_hash, &data.transfers)
            .map(|_| data.block_hash)
    }

    fn delete(&mut self, key: BlockHash) -> Result<(), BlockStoreError> {
        self.block_store.delete_transfers(&mut self.txn, &key)
    }
}

impl DataWriter<Cow<'static, [u8]>, StateStore> for IndexedLmdbBlockStoreRWTransaction<'_> {
    fn write(&mut self, data: &StateStore) -> Result<Cow<'static, [u8]>, BlockStoreError> {
        self.block_store
            .write_state_store(&mut self.txn, data.key.clone(), &data.value)?;
        Ok(data.key.clone())
    }

    fn delete(&mut self, key: Cow<'static, [u8]>) -> Result<(), BlockStoreError> {
        self.block_store.delete_state_store(&mut self.txn, key)
    }
}

impl DataReader<TransactionHash, Transaction> for IndexedLmdbBlockStoreRWTransaction<'_> {
    fn read(&self, query: TransactionHash) -> Result<Option<Transaction>, BlockStoreError> {
        self.block_store
            .transaction_dbs
            .get(&self.txn, &query)
            .map_err(|err| BlockStoreError::InternalStorage(Box::new(err)))
    }

    fn exists(&self, query: TransactionHash) -> Result<bool, BlockStoreError> {
        self.block_store.transaction_exists(&self.txn, &query)
    }
}

impl DataReader<BlockHash, BlockSignatures> for IndexedLmdbBlockStoreRWTransaction<'_> {
    fn read(&self, key: BlockHash) -> Result<Option<BlockSignatures>, BlockStoreError> {
        self.block_store.get_block_signatures(&self.txn, &key)
    }

    fn exists(&self, key: BlockHash) -> Result<bool, BlockStoreError> {
        self.block_store.block_signatures_exist(&self.txn, &key)
    }
}

impl DataReader<TransactionHash, BTreeSet<Approval>> for IndexedLmdbBlockStoreRWTransaction<'_> {
    fn read(&self, query: TransactionHash) -> Result<Option<BTreeSet<Approval>>, BlockStoreError> {
        self.block_store
            .finalized_transaction_approvals_dbs
            .get(&self.txn, &query)
            .map_err(|err| BlockStoreError::InternalStorage(Box::new(err)))
    }

    fn exists(&self, query: TransactionHash) -> Result<bool, BlockStoreError> {
        self.block_store
            .finalized_transaction_approvals_dbs
            .exists(&self.txn, &query)
            .map_err(|err| BlockStoreError::InternalStorage(Box::new(err)))
    }
}

impl DataReader<BlockHash, Block> for IndexedLmdbBlockStoreRWTransaction<'_> {
    fn read(&self, key: BlockHash) -> Result<Option<Block>, BlockStoreError> {
        self.block_store.get_single_block(&self.txn, &key)
    }

    fn exists(&self, key: BlockHash) -> Result<bool, BlockStoreError> {
        self.block_store.block_exists(&self.txn, &key)
    }
}

impl DataReader<BlockHash, BlockHeader> for IndexedLmdbBlockStoreRWTransaction<'_> {
    fn read(&self, key: BlockHash) -> Result<Option<BlockHeader>, BlockStoreError> {
        self.block_store.get_single_block_header(&self.txn, &key)
    }

    fn exists(&self, key: BlockHash) -> Result<bool, BlockStoreError> {
        self.block_store.block_header_exists(&self.txn, &key)
    }
}

impl DataReader<TransactionHash, ExecutionResult> for IndexedLmdbBlockStoreRWTransaction<'_> {
    fn read(&self, query: TransactionHash) -> Result<Option<ExecutionResult>, BlockStoreError> {
        self.block_store
            .execution_result_dbs
            .get(&self.txn, &query)
            .map_err(|err| BlockStoreError::InternalStorage(Box::new(err)))
    }

    fn exists(&self, query: TransactionHash) -> Result<bool, BlockStoreError> {
        self.block_store
            .execution_result_dbs
            .exists(&self.txn, &query)
            .map_err(|err| BlockStoreError::InternalStorage(Box::new(err)))
    }
}

impl DataReader<BlockHash, Vec<Transfer>> for IndexedLmdbBlockStoreRWTransaction<'_> {
    fn read(&self, key: BlockHash) -> Result<Option<Vec<Transfer>>, BlockStoreError> {
        self.block_store.get_transfers(&self.txn, &key)
    }

    fn exists(&self, key: BlockHash) -> Result<bool, BlockStoreError> {
        self.block_store.has_transfers(&self.txn, &key)
    }
}

#[cfg(test)]
mod tests {
    use lmdb::{Transaction as _, WriteFlags};
    use tempfile::TempDir;

    use casper_types::{
        execution::ExecutionResultV2, testing::TestRng, BlockBodyV1, BlockBodyV2, BlockHeaderV1,
        BlockHeaderV2, BlockSignaturesV1, TestBlockBuilder, TestBlockV1Builder,
    };

    use super::*;

    const MAX_DB_SIZE: usize = 256 * 1024 * 1024;

    /// The era from which [`populate`]d blocks are purged by a hard reset using
    /// [`reset_protocol_version`].
    const RESET_ERA: EraId = EraId::new(4);

    /// A protocol version other than that of any test block which doesn't specify one.
    fn reset_protocol_version() -> ProtocolVersion {
        ProtocolVersion::from_parts(99, 0, 0)
    }

    /// Builds the indices without a hard reset, which should leave nothing to purge.
    fn build_indices(
        store: &LmdbBlockStore,
        worker_count: usize,
        batch_size: usize,
    ) -> Result<BlockStoreIndices, BlockStoreError> {
        let (indices, purge) = IndexedLmdbBlockStore::build_indices_in_parallel(
            store,
            None,
            ProtocolVersion::V1_0_0,
            worker_count,
            batch_size,
        )?;
        assert!(purge.block_hashes.is_empty());
        assert!(purge.block_body_hashes.is_empty());
        assert!(purge.transaction_hashes.is_empty());
        Ok(indices)
    }

    /// Returns the transaction index in a form that can be compared.
    fn comparable(
        index: &BTreeMap<TransactionHash, BlockHashHeightAndEra>,
    ) -> BTreeMap<TransactionHash, (BlockHash, u64, EraId)> {
        index
            .iter()
            .map(|(hash, details)| {
                (
                    *hash,
                    (details.block_hash, details.block_height, details.era_id),
                )
            })
            .collect()
    }

    /// A block store's contents, along with the indices expected from them.
    #[derive(Default)]
    struct Expected {
        block_height_index: BTreeMap<u64, BlockHash>,
        switch_block_era_id_index: BTreeMap<EraId, BlockHash>,
        transaction_hash_index: BTreeMap<TransactionHash, BlockHashHeightAndEra>,
    }

    impl Expected {
        fn add(
            &mut self,
            hash: BlockHash,
            height: u64,
            era_id: EraId,
            is_switch_block: bool,
            transaction_hashes: Vec<TransactionHash>,
        ) {
            let _ = self.block_height_index.insert(height, hash);
            if is_switch_block {
                let _ = self.switch_block_era_id_index.insert(era_id, hash);
            }
            for transaction_hash in transaction_hashes {
                let _ = self.transaction_hash_index.insert(
                    transaction_hash,
                    BlockHashHeightAndEra::new(hash, height, era_id),
                );
            }
        }

        fn assert_matches(&self, indices: &BlockStoreIndices) {
            assert_eq!(self.block_height_index, indices.block_height_index);
            assert_eq!(
                self.switch_block_era_id_index,
                indices.switch_block_era_id_index
            );
            assert_eq!(
                comparable(&self.transaction_hash_index),
                comparable(&indices.transaction_hash_index)
            );
        }

        fn assert_matches_store(&self, indexed: &IndexedLmdbBlockStore) {
            assert_eq!(self.block_height_index, indexed.block_height_index);
            assert_eq!(
                self.switch_block_era_id_index,
                indexed.switch_block_era_id_index
            );
            assert_eq!(
                comparable(&self.transaction_hash_index),
                comparable(&indexed.transaction_hash_index)
            );
        }

        /// The expected indices once a hard reset has purged every block from `era_id` onwards.
        fn before_era(&self, era_id: EraId) -> Expected {
            let mut expected = Expected {
                switch_block_era_id_index: self
                    .switch_block_era_id_index
                    .range(..era_id)
                    .map(|(era_id, hash)| (*era_id, *hash))
                    .collect(),
                ..Expected::default()
            };
            for (hash, details) in &self.transaction_hash_index {
                if details.era_id < era_id {
                    let _ = expected.transaction_hash_index.insert(
                        *hash,
                        BlockHashHeightAndEra::new(
                            details.block_hash,
                            details.block_height,
                            details.era_id,
                        ),
                    );
                }
            }
            expected.block_height_index = self
                .block_height_index
                .iter()
                .filter(|(height, _)| **height < FIRST_HEIGHT_FROM_RESET_ERA)
                .map(|(height, hash)| (*height, *hash))
                .collect();
            expected
        }
    }

    /// The height of the first [`populate`]d block in [`RESET_ERA`].
    const FIRST_HEIGHT_FROM_RESET_ERA: u64 = 200;

    /// The keys of a block and of the records that depend on it.
    struct StoredBlock {
        hash: BlockHash,
        body_hash: Digest,
        transaction_hashes: Vec<TransactionHash>,
    }

    /// Stores signatures for each block, and the transactions and their execution results.
    fn put_dependents(
        rng: &mut TestRng,
        store: &LmdbBlockStore,
        expected: &Expected,
    ) -> Vec<StoredBlock> {
        let mut txn = store.env.begin_rw_txn().unwrap();
        let mut stored_blocks = vec![];
        for hash in expected.block_height_index.values() {
            let header = store
                .block_header_dbs
                .get(&txn, hash)
                .unwrap()
                .expect("should have header");
            let signatures = BlockSignatures::V1(BlockSignaturesV1::new(*hash, header.era_id()));
            assert!(store
                .block_metadata_dbs
                .put(&mut txn, hash, &signatures, true)
                .unwrap());
            let transaction_hashes: Vec<_> = expected
                .transaction_hash_index
                .iter()
                .filter(|(_, details)| details.block_hash == *hash)
                .map(|(transaction_hash, _)| *transaction_hash)
                .collect();
            for transaction_hash in &transaction_hashes {
                let result = ExecutionResult::from(ExecutionResultV2::random(rng));
                assert!(store
                    .execution_result_dbs
                    .put(&mut txn, transaction_hash, &result, true)
                    .unwrap());
                let transaction = Transaction::random(rng);
                assert!(store
                    .transaction_dbs
                    .put(&mut txn, transaction_hash, &transaction, true)
                    .unwrap());
            }
            stored_blocks.push(StoredBlock {
                hash: *hash,
                body_hash: *header.body_hash(),
                transaction_hashes,
            });
        }
        txn.commit().unwrap();
        stored_blocks
    }

    /// Asserts whether a block and its dependent records are stored. Purging a block never removes
    /// its transactions.
    fn assert_stored(store: &LmdbBlockStore, block: &StoredBlock, is_stored: bool) {
        let txn = store.env.begin_ro_txn().unwrap();
        let exists = store.block_header_dbs.exists(&txn, &block.hash).unwrap();
        assert_eq!(exists, is_stored);
        let exists = store.block_body_dbs.exists(&txn, &block.body_hash).unwrap();
        assert_eq!(exists, is_stored);
        let exists = store.block_metadata_dbs.exists(&txn, &block.hash).unwrap();
        assert_eq!(exists, is_stored);
        for transaction_hash in &block.transaction_hashes {
            let exists = store
                .execution_result_dbs
                .exists(&txn, transaction_hash)
                .unwrap();
            assert_eq!(exists, is_stored);
            assert!(store
                .transaction_dbs
                .exists(&txn, transaction_hash)
                .unwrap());
        }
    }

    /// Asserts that only the blocks from before [`RESET_ERA`] are still stored.
    fn assert_purged_from_reset_era(store: &LmdbBlockStore, stored_blocks: &[StoredBlock]) {
        assert_eq!(stored_blocks.len(), 401);
        for (height, block) in stored_blocks.iter().enumerate() {
            let is_stored = (height as u64) < FIRST_HEIGHT_FROM_RESET_ERA;
            assert_stored(store, block, is_stored);
        }
    }

    fn new_store(dir: &TempDir) -> LmdbBlockStore {
        LmdbBlockStore::new(dir.path(), MAX_DB_SIZE).expect("should create block store")
    }

    fn put_current(store: &LmdbBlockStore, header: BlockHeaderV2, body: BlockBodyV2) -> BlockHash {
        let header = BlockHeader::V2(header);
        let hash = header.block_hash();
        let mut txn = store.env.begin_rw_txn().unwrap();
        store
            .block_header_dbs
            .put(&mut txn, &hash, &header, true)
            .unwrap();
        store
            .block_body_dbs
            .put(&mut txn, header.body_hash(), &BlockBody::V2(body), true)
            .unwrap();
        txn.commit().unwrap();
        hash
    }

    fn put_legacy(
        store: &LmdbBlockStore,
        hash: &BlockHash,
        header: &BlockHeaderV1,
        body: &BlockBodyV1,
    ) {
        let mut txn = store.env.begin_rw_txn().unwrap();
        assert!(store
            .block_header_dbs
            .put_legacy(&mut txn, hash, header, true));
        assert!(store
            .block_body_dbs
            .put_legacy(&mut txn, header.body_hash(), body, true));
        txn.commit().unwrap();
    }

    fn put_v2_block(
        rng: &mut TestRng,
        store: &LmdbBlockStore,
        expected: &mut Expected,
        height: u64,
        era: u64,
        is_switch_block: bool,
        transaction_count: usize,
    ) {
        let block = TestBlockBuilder::new()
            .height(height)
            .era(era)
            .switch_block(is_switch_block)
            .random_transactions(transaction_count, rng)
            .build(rng);
        let transaction_hashes = block.all_transactions().copied().collect();
        let hash = put_current(store, block.header().clone(), block.body().clone());
        expected.add(
            hash,
            height,
            era.into(),
            is_switch_block,
            transaction_hashes,
        );
    }

    /// Stores V2 blocks, V1 blocks, and a block in both databases, returning the expected indices.
    fn populate(rng: &mut TestRng, store: &LmdbBlockStore) -> Expected {
        let mut expected = Expected::default();
        let mut height = 0;
        for era in 0..4 {
            for block_in_era in 0..50 {
                let is_switch_block = block_in_era == 49;
                let block = TestBlockV1Builder::new()
                    .height(height)
                    .era(era)
                    .switch_block(is_switch_block)
                    .random_deploys((block_in_era % 3) as usize, rng)
                    .build(rng);
                put_legacy(store, block.hash(), block.header(), block.body());
                let transaction_hashes = block
                    .body()
                    .deploy_and_transfer_hashes()
                    .map(TransactionHash::from)
                    .collect();
                expected.add(
                    *block.hash(),
                    height,
                    era.into(),
                    is_switch_block,
                    transaction_hashes,
                );
                height += 1;
            }
        }

        // A block in both databases, under both encodings: it should be indexed once.
        let block = TestBlockV1Builder::new()
            .height(height)
            .era(4)
            .switch_block(false)
            .build(rng);
        put_legacy(store, block.hash(), block.header(), block.body());
        let mut txn = store.env.begin_rw_txn().unwrap();
        store
            .block_header_dbs
            .put(
                &mut txn,
                block.hash(),
                &BlockHeader::V1(block.header().clone()),
                true,
            )
            .unwrap();
        txn.commit().unwrap();
        expected.add(*block.hash(), height, 4.into(), false, vec![]);
        height += 1;

        for era in 4..8 {
            for block_in_era in 0..50 {
                put_v2_block(
                    rng,
                    store,
                    &mut expected,
                    height,
                    era,
                    block_in_era == 49,
                    (block_in_era % 3) as usize,
                );
                height += 1;
            }
        }
        expected
    }

    /// Enough blocks for every worker to be waiting on a full channel when given a batch size of 1.
    fn populate_enough_to_fill_channel(rng: &mut TestRng, store: &LmdbBlockStore) {
        let mut expected = Expected::default();
        for height in 1_000..1_100 {
            put_v2_block(rng, store, &mut expected, height, 0, false, 0);
        }
    }

    #[test]
    fn parallel_scan_should_match_expected_indices_for_any_worker_count_and_batch_size() {
        let mut rng = TestRng::new();
        let dir = TempDir::new().unwrap();
        let store = new_store(&dir);
        let expected = populate(&mut rng, &store);

        for worker_count in [1, 2, INDEXING_WORKER_COUNT, MAX_TRANSACTIONS as usize] {
            for batch_size in [1, 7, INDEXING_BATCH_SIZE] {
                let indices =
                    build_indices(&store, worker_count, batch_size).expect("should build indices");
                expected.assert_matches(&indices);
            }
        }
    }

    #[test]
    fn hard_reset_beyond_every_block_should_retain_everything() {
        let mut rng = TestRng::new();
        let dir = TempDir::new().unwrap();
        let store = new_store(&dir);
        let expected = populate(&mut rng, &store);
        let stored_blocks = put_dependents(&mut rng, &store, &expected);
        drop(store);

        for hard_reset in [None, Some(EraId::new(u64::MAX))] {
            let indexed =
                IndexedLmdbBlockStore::new(new_store(&dir), hard_reset, ProtocolVersion::V1_0_0)
                    .expect("should index");
            expected.assert_matches_store(&indexed);
            for block in &stored_blocks {
                assert_stored(&indexed.block_store, block, true);
            }
        }
    }

    #[test]
    fn parallel_scan_should_handle_empty_store() {
        let dir = TempDir::new().unwrap();
        let store = new_store(&dir);
        let indices = build_indices(&store, INDEXING_WORKER_COUNT, INDEXING_BATCH_SIZE)
            .expect("should build indices");
        Expected::default().assert_matches(&indices);
    }

    #[test]
    fn hard_reset_should_purge_blocks_and_their_dependent_records() {
        let mut rng = TestRng::new();
        let dir = TempDir::new().unwrap();
        let store = new_store(&dir);
        let expected = populate(&mut rng, &store);
        let stored_blocks = put_dependents(&mut rng, &store, &expected);
        drop(store);

        let indexed =
            IndexedLmdbBlockStore::new(new_store(&dir), Some(RESET_ERA), reset_protocol_version())
                .expect("should index");

        expected
            .before_era(RESET_ERA)
            .assert_matches_store(&indexed);
        // This includes the block stored in both header databases: `exists` checks them both.
        assert_purged_from_reset_era(&indexed.block_store, &stored_blocks);
        drop(indexed);

        // Starting up again with the same hard reset should have nothing more to do.
        let indexed =
            IndexedLmdbBlockStore::new(new_store(&dir), Some(RESET_ERA), reset_protocol_version())
                .expect("should index");
        expected
            .before_era(RESET_ERA)
            .assert_matches_store(&indexed);
        assert_purged_from_reset_era(&indexed.block_store, &stored_blocks);
    }

    #[test]
    fn hard_reset_should_find_the_same_purge_for_any_worker_count_and_batch_size() {
        let mut rng = TestRng::new();
        let dir = TempDir::new().unwrap();
        let store = new_store(&dir);
        let expected = populate(&mut rng, &store);
        let stored_blocks = put_dependents(&mut rng, &store, &expected);

        let is_purged = |block: &&StoredBlock| {
            expected
                .before_era(RESET_ERA)
                .block_height_index
                .values()
                .all(|hash| *hash != block.hash)
        };
        let expected_block_hashes: HashSet<_> = stored_blocks
            .iter()
            .filter(is_purged)
            .map(|block| block.hash)
            .collect();
        let expected_body_hashes: HashSet<_> = stored_blocks
            .iter()
            .filter(is_purged)
            .map(|block| block.body_hash)
            .collect();
        let expected_transaction_hashes: HashSet<_> = stored_blocks
            .iter()
            .filter(is_purged)
            .flat_map(|block| block.transaction_hashes.iter().copied())
            .collect();

        for worker_count in [1, 2, INDEXING_WORKER_COUNT] {
            for batch_size in [1, 7, INDEXING_BATCH_SIZE] {
                let (indices, purge) = IndexedLmdbBlockStore::build_indices_in_parallel(
                    &store,
                    Some(RESET_ERA),
                    reset_protocol_version(),
                    worker_count,
                    batch_size,
                )
                .expect("should build indices");
                expected.before_era(RESET_ERA).assert_matches(&indices);
                assert_eq!(expected_block_hashes, purge.block_hashes);
                assert_eq!(expected_body_hashes, purge.block_body_hashes);
                assert_eq!(expected_transaction_hashes, purge.transaction_hashes);
            }
        }
    }

    #[test]
    fn hard_reset_interrupted_before_commit_should_leave_the_store_intact() {
        let mut rng = TestRng::new();
        let dir = TempDir::new().unwrap();
        let store = new_store(&dir);
        let expected = populate(&mut rng, &store);
        let stored_blocks = put_dependents(&mut rng, &store, &expected);

        // Everything has been deleted when the node crashes, just short of committing.
        let (_, purge) = IndexedLmdbBlockStore::build_indices_in_parallel(
            &store,
            Some(RESET_ERA),
            reset_protocol_version(),
            INDEXING_WORKER_COUNT,
            INDEXING_BATCH_SIZE,
        )
        .expect("should build indices");
        let mut txn = store.env.begin_rw_txn().unwrap();
        delete_purged_entries(&store, &mut txn, &purge).expect("should delete");
        txn.abort();
        drop(store);

        // Without the hard reset, the node should find every block complete, including the tip.
        let indexed = IndexedLmdbBlockStore::new(new_store(&dir), None, reset_protocol_version())
            .expect("should index");
        expected.assert_matches_store(&indexed);
        for block in &stored_blocks {
            assert_stored(&indexed.block_store, block, true);
        }
        let tip_block: Option<Block> = indexed.checkout_ro().unwrap().read(Tip).unwrap();
        assert_eq!(tip_block.unwrap().height(), 400);
        drop(indexed);

        // With the hard reset, the node should carry out the whole purge.
        let indexed =
            IndexedLmdbBlockStore::new(new_store(&dir), Some(RESET_ERA), reset_protocol_version())
                .expect("should index");
        expected
            .before_era(RESET_ERA)
            .assert_matches_store(&indexed);
        assert_purged_from_reset_era(&indexed.block_store, &stored_blocks);
    }

    #[test]
    fn hard_reset_should_retain_blocks_from_the_current_protocol_version() {
        let mut rng = TestRng::new();
        let dir = TempDir::new().unwrap();
        let store = new_store(&dir);
        let mut expected = Expected::default();
        let purged = TestBlockBuilder::new()
            .height(0)
            .era(RESET_ERA)
            .switch_block(false)
            .random_transactions(1, &mut rng)
            .build(&mut rng);
        let purged_hash = put_current(&store, purged.header().clone(), purged.body().clone());
        let retained = TestBlockBuilder::new()
            .height(1)
            .era(RESET_ERA)
            .switch_block(false)
            .protocol_version(reset_protocol_version())
            .random_transactions(1, &mut rng)
            .build(&mut rng);
        let retained_hash = put_current(&store, retained.header().clone(), retained.body().clone());
        expected.add(
            retained_hash,
            1,
            RESET_ERA,
            false,
            retained.all_transactions().copied().collect(),
        );
        drop(store);

        let indexed =
            IndexedLmdbBlockStore::new(new_store(&dir), Some(RESET_ERA), reset_protocol_version())
                .expect("should index");

        expected.assert_matches_store(&indexed);
        let txn = indexed.block_store.env.begin_ro_txn().unwrap();
        let block_store = &indexed.block_store;
        assert!(!block_store
            .block_header_dbs
            .exists(&txn, &purged_hash)
            .unwrap());
        assert!(block_store
            .block_header_dbs
            .exists(&txn, &retained_hash)
            .unwrap());
        let exists = block_store
            .block_body_dbs
            .exists(&txn, purged.header().body_hash());
        assert!(!exists.unwrap());
        let exists = block_store
            .block_body_dbs
            .exists(&txn, retained.header().body_hash());
        assert!(exists.unwrap());
    }

    #[test]
    fn hard_reset_should_retain_a_body_shared_with_a_retained_block() {
        let mut rng = TestRng::new();
        let dir = TempDir::new().unwrap();
        let store = new_store(&dir);
        let mut build_empty_block = |height: u64, era: EraId| {
            TestBlockBuilder::new()
                .height(height)
                .era(era)
                .switch_block(false)
                .random_transactions(0, &mut rng)
                .build(&mut rng)
        };
        let retained = build_empty_block(0, EraId::new(0));
        let purged = build_empty_block(1, RESET_ERA);
        assert_eq!(retained.header().body_hash(), purged.header().body_hash());
        let retained_hash = put_current(&store, retained.header().clone(), retained.body().clone());
        let purged_hash = put_current(&store, purged.header().clone(), purged.body().clone());
        drop(store);

        let indexed =
            IndexedLmdbBlockStore::new(new_store(&dir), Some(RESET_ERA), reset_protocol_version())
                .expect("should index");

        let txn = indexed.block_store.env.begin_ro_txn().unwrap();
        let block_store = &indexed.block_store;
        assert!(block_store
            .block_header_dbs
            .exists(&txn, &retained_hash)
            .unwrap());
        assert!(!block_store
            .block_header_dbs
            .exists(&txn, &purged_hash)
            .unwrap());
        let exists = block_store
            .block_body_dbs
            .exists(&txn, retained.header().body_hash());
        assert!(exists.unwrap());
    }

    #[test]
    fn parallel_scan_should_report_conflicting_blocks_at_the_same_height() {
        let mut rng = TestRng::new();
        let dir = TempDir::new().unwrap();
        let store = new_store(&dir);
        let mut expected = Expected::default();
        put_v2_block(&mut rng, &store, &mut expected, 0, 0, false, 0);
        put_v2_block(&mut rng, &store, &mut expected, 0, 0, false, 0);
        populate_enough_to_fill_channel(&mut rng, &store);

        let result = build_indices(&store, INDEXING_WORKER_COUNT, 1);
        assert!(matches!(
            result,
            Err(BlockStoreError::DuplicateBlock { .. })
        ));
    }

    #[test]
    fn parallel_scan_should_report_conflicting_switch_blocks() {
        let mut rng = TestRng::new();
        let dir = TempDir::new().unwrap();
        let store = new_store(&dir);
        let mut expected = Expected::default();
        put_v2_block(&mut rng, &store, &mut expected, 0, 0, true, 0);
        put_v2_block(&mut rng, &store, &mut expected, 1, 0, true, 0);
        populate_enough_to_fill_channel(&mut rng, &store);

        let result = build_indices(&store, INDEXING_WORKER_COUNT, 1);
        assert!(matches!(
            result,
            Err(BlockStoreError::DuplicateEraId { .. })
        ));
    }

    #[test]
    fn parallel_scan_should_report_transaction_in_two_blocks() {
        let mut rng = TestRng::new();
        let dir = TempDir::new().unwrap();
        let store = new_store(&dir);
        let transaction = Transaction::random(&mut rng);
        for height in 0..2 {
            let block = TestBlockBuilder::new()
                .height(height)
                .era(0)
                .switch_block(false)
                .transactions([&transaction])
                .build(&mut rng);
            let _ = put_current(&store, block.header().clone(), block.body().clone());
        }
        populate_enough_to_fill_channel(&mut rng, &store);

        let result = build_indices(&store, INDEXING_WORKER_COUNT, 1);
        assert!(matches!(
            result,
            Err(BlockStoreError::DuplicateTransaction { .. })
        ));
    }

    #[test]
    fn parallel_scan_should_report_corrupt_header() {
        let mut rng = TestRng::new();
        let dir = TempDir::new().unwrap();
        let store = new_store(&dir);
        populate_enough_to_fill_channel(&mut rng, &store);
        let mut txn = store.env.begin_rw_txn().unwrap();
        txn.put(
            store.block_header_dbs.current,
            &[0u8; 32],
            &[255u8; 8],
            WriteFlags::empty(),
        )
        .unwrap();
        txn.commit().unwrap();

        let result = build_indices(&store, INDEXING_WORKER_COUNT, 1);
        assert!(matches!(result, Err(BlockStoreError::InternalStorage(_))));
    }
}
