//! Common types used across multiple components.

pub(crate) mod appendable_block;
mod block;
mod chunkable;
mod evm_transaction_batch;
mod exit_code;
mod max_ttl;
mod node_config;
mod node_id;
/// Peers map.
mod status_feed;
mod sync_leap;
pub(crate) mod sync_leap_validation_metadata;
pub(crate) mod transaction;
mod validator_matrix;
mod value_or_chunk;

use std::fmt::Debug;

use rand::{CryptoRng, RngCore};
#[cfg(not(test))]
use rand_chacha::ChaCha20Rng;
use thiserror::Error;

pub(crate) use block::{
    compute_approvals_checksum, create_single_block_rewarded_signatures,
    BlockExecutionResultsOrChunkId, BlockPayload, BlockWithMetadata, ForwardMetaBlock,
    InvalidProposalError, MetaBlock, MetaBlockMergeError, MetaBlockState,
};
pub use block::{BlockExecutionResultsOrChunk, ExecutableBlock, FinalizedBlock, InternalEraReport};
pub(crate) use casper_storage::block_store::types::TransactionHeader;
pub use chunkable::Chunkable;
pub use datasize::DataSize;
#[cfg(test)]
pub(crate) use evm_transaction_batch::EvmTransactionBatchError;
pub(crate) use evm_transaction_batch::{
    check_follows as check_evm_transaction_batch_follows,
    order_key as evm_transaction_batch_order_key, BatchedTransaction, EvmTransactionBatch,
    EvmTransactionBatchId, EVM_TRANSACTION_BATCH_SIZE_CEILING, MIN_EVM_TRANSACTION_BATCH_SIZE,
};
pub use exit_code::ExitCode;
pub(crate) use max_ttl::MaxTtl;
pub use node_config::{NodeConfig, SyncHandling};
pub(crate) use node_id::NodeId;
pub use status_feed::{ChainspecInfo, GetStatusResult, StatusFeed};
pub(crate) use sync_leap::{GlobalStatesMetadata, SyncLeap, SyncLeapIdentifier};
pub(crate) use transaction::{
    GossipedTransaction, GossipedTransactionId, LegacyDeploy, MetaTransaction,
    TransactionFootprint, TransactionProvenance,
};
pub(crate) use validator_matrix::{EraValidatorWeights, SignatureWeight, ValidatorMatrix};
pub use value_or_chunk::{
    ChunkingError, TrieOrChunk, TrieOrChunkId, TrieOrChunkIdDisplay, ValueOrChunk,
};

/// An object-safe RNG trait that requires a cryptographically strong random number generator.
pub trait CryptoRngCore: CryptoRng + RngCore {}

impl<T> CryptoRngCore for T where T: CryptoRng + RngCore + ?Sized {}

/// The cryptographically secure RNG used throughout the node.
#[cfg(not(test))]
pub type NodeRng = ChaCha20Rng;

/// The RNG used throughout the node for testing.
#[cfg(test)]
pub type NodeRng = casper_types::testing::TestRng;

/// The variants in the given types are expected to all be the same.
#[derive(Debug, Error)]
#[error("mismatch in variants: {0:?}")]
pub struct VariantMismatch(pub(super) Box<dyn Debug + Send + Sync>);
