use std::{
    collections::{BTreeMap, BTreeSet},
    fmt::{self, Display, Formatter},
};

use datasize::DataSize;
use serde::{Deserialize, Serialize};
use thiserror::Error;

use casper_types::{
    bytesrepr::{self, FromBytes, ToBytes, U8_SERIALIZED_LENGTH},
    global_state::TrieMerkleProof,
    Block, BlockHash, Digest, Key, StoredValue, TimeDiff, Timestamp, TransactionHash,
};

use crate::global_state::trie_store::operations::compute_state_hash;

/// The name of the checksum registry entry holding the checksum of a block's
/// [`CanonicalExpirations`].
///
/// Like the approvals checksum, the entry is present for every block, over an empty map for a block
/// without transactions with a subjective expiration. Only blocks executed before canonical
/// expirations were introduced lack it; those can't include such transactions.
pub const CANONICAL_EXPIRATIONS_CHECKSUM_NAME: &str = "canonical_expirations_checksum";

/// Returns 'true' if transaction of this kind doesn't have expiration data attached in the payload.
/// Instead the node needs to keep a subjective expiration data for it.
pub fn has_subjective_expiration(transaction_hash: &TransactionHash) -> bool {
    match transaction_hash {
        TransactionHash::Deploy(_) | TransactionHash::V1(_) => false,
        TransactionHash::Evm(_) => true,
    }
}

/// The canonical expirations of a block: the timestamp and TTL with which it includes each of its
/// transactions with a subjective expiration, by transaction hash.
///
/// These are not the expirations of all of the block's transactions, only of those which
/// structurally don't hold expiration information in their signed payload (see
/// [`has_subjective_expiration`]). Each node keeps its own, subjective, record of those; the block
/// carries its proposer's, which, once the block is executed and committed to by its checksum
/// registry, are the canonical ones every node aligns its record with.
pub type CanonicalExpirations = BTreeMap<TransactionHash, (Timestamp, TimeDiff)>;

/// Returns the checksum of a block's canonical expirations: the hash of their bytesrepr encoding.
pub fn compute_canonical_expirations_checksum(
    canonical_expirations: &CanonicalExpirations,
) -> Result<Digest, bytesrepr::Error> {
    Ok(Digest::hash(canonical_expirations.to_bytes()?))
}

const V1_TAG: u8 = 0;

/// Data about an executed block which is not part of the block itself, committed to by the
/// block's state root hash.
///
/// Only blocks which have such data have `BlockExtensions`.
#[derive(DataSize, Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum BlockExtensions {
    /// Version 1.
    V1(BlockExtensionsV1),
}

/// Version 1 of [`BlockExtensions`].
#[derive(DataSize, Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct BlockExtensionsV1 {
    /// The hash of the block.
    block_hash: BlockHash,
    /// The block's canonical expirations: see [`CanonicalExpirations`].
    #[data_size(skip)]
    canonical_expirations: CanonicalExpirations,
    /// The Merkle proof of the checksum registry holding the checksum of `canonical_expirations`.
    #[data_size(skip)]
    merkle_proof_checksum_registry: TrieMerkleProof<Key, StoredValue>,
}

impl BlockExtensions {
    /// Returns new `BlockExtensions` of the latest version.
    pub fn new(
        block_hash: BlockHash,
        canonical_expirations: CanonicalExpirations,
        merkle_proof_checksum_registry: TrieMerkleProof<Key, StoredValue>,
    ) -> Self {
        BlockExtensions::V1(BlockExtensionsV1 {
            block_hash,
            canonical_expirations,
            merkle_proof_checksum_registry,
        })
    }

    /// Returns the hash of the block.
    pub fn block_hash(&self) -> &BlockHash {
        match self {
            BlockExtensions::V1(v1) => &v1.block_hash,
        }
    }

    /// Returns the block's canonical expirations (see [`CanonicalExpirations`]).
    pub fn canonical_expirations(&self) -> &CanonicalExpirations {
        match self {
            BlockExtensions::V1(v1) => &v1.canonical_expirations,
        }
    }

    /// Returns the timestamp and TTL with which the given transaction was included in the block,
    /// or `None` if it has no subjective expiration or isn't in the block.
    pub fn canonical_expiration(
        &self,
        transaction_hash: &TransactionHash,
    ) -> Option<(Timestamp, TimeDiff)> {
        self.canonical_expirations().get(transaction_hash).copied()
    }

    fn merkle_proof_checksum_registry(&self) -> &TrieMerkleProof<Key, StoredValue> {
        match self {
            BlockExtensions::V1(v1) => &v1.merkle_proof_checksum_registry,
        }
    }

    /// Verifies these extensions against `block`.
    pub fn verify(&self, block: &Block) -> Result<(), BlockExtensionsValidationError> {
        if self.block_hash() != block.hash() {
            return Err(BlockExtensionsValidationError::BlockHashMismatch {
                expected: *block.hash(),
                actual: *self.block_hash(),
            });
        }

        let Block::V2(v2_block) = block else {
            return Err(BlockExtensionsValidationError::LegacyBlock);
        };
        let hashes_with_subjective_expiration: BTreeSet<&TransactionHash> = v2_block
            .all_transactions()
            .filter(|transaction_hash| has_subjective_expiration(transaction_hash))
            .collect();
        if !self
            .canonical_expirations()
            .keys()
            .eq(hashes_with_subjective_expiration)
        {
            return Err(BlockExtensionsValidationError::CanonicalExpirationsMismatch);
        }

        let merkle_proof = self.merkle_proof_checksum_registry();
        if *merkle_proof.key() != Key::ChecksumRegistry {
            return Err(BlockExtensionsValidationError::InvalidKeyType);
        }
        let proof_state_root_hash = compute_state_hash(merkle_proof)
            .map_err(BlockExtensionsValidationError::TrieMerkleProof)?;
        if proof_state_root_hash != *block.state_root_hash() {
            return Err(BlockExtensionsValidationError::StateRootHashMismatch {
                proof_state_root_hash,
                block_state_root_hash: *block.state_root_hash(),
            });
        }

        let value_in_proof = merkle_proof
            .value()
            .as_cl_value()
            .and_then(|cl_value| cl_value.clone().into_t().ok())
            .and_then(|registry: BTreeMap<String, Digest>| {
                registry.get(CANONICAL_EXPIRATIONS_CHECKSUM_NAME).copied()
            })
            .ok_or(BlockExtensionsValidationError::MissingCanonicalExpirationsChecksum)?;
        let computed_checksum =
            compute_canonical_expirations_checksum(self.canonical_expirations())
                .map_err(BlockExtensionsValidationError::CanonicalExpirationsChecksum)?;
        if value_in_proof != computed_checksum {
            return Err(
                BlockExtensionsValidationError::CanonicalExpirationsChecksumMismatch {
                    computed_checksum,
                    value_in_proof,
                },
            );
        }

        Ok(())
    }
}

impl Display for BlockExtensions {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> fmt::Result {
        write!(formatter, "block extensions for {}", self.block_hash())
    }
}

impl ToBytes for BlockExtensions {
    fn write_bytes(&self, writer: &mut Vec<u8>) -> Result<(), bytesrepr::Error> {
        match self {
            BlockExtensions::V1(v1) => {
                writer.push(V1_TAG);
                v1.block_hash.write_bytes(writer)?;
                v1.canonical_expirations.write_bytes(writer)?;
                v1.merkle_proof_checksum_registry.write_bytes(writer)
            }
        }
    }

    fn to_bytes(&self) -> Result<Vec<u8>, bytesrepr::Error> {
        let mut buffer = bytesrepr::allocate_buffer(self)?;
        self.write_bytes(&mut buffer)?;
        Ok(buffer)
    }

    fn serialized_length(&self) -> usize {
        U8_SERIALIZED_LENGTH
            + match self {
                BlockExtensions::V1(v1) => {
                    v1.block_hash.serialized_length()
                        + v1.canonical_expirations.serialized_length()
                        + v1.merkle_proof_checksum_registry.serialized_length()
                }
            }
    }
}

impl FromBytes for BlockExtensions {
    fn from_bytes(bytes: &[u8]) -> Result<(Self, &[u8]), bytesrepr::Error> {
        let (tag, remainder) = u8::from_bytes(bytes)?;
        match tag {
            V1_TAG => {
                let (block_hash, remainder) = BlockHash::from_bytes(remainder)?;
                let (canonical_expirations, remainder) =
                    CanonicalExpirations::from_bytes(remainder)?;
                let (merkle_proof_checksum_registry, remainder) =
                    TrieMerkleProof::<Key, StoredValue>::from_bytes(remainder)?;
                Ok((
                    BlockExtensions::V1(BlockExtensionsV1 {
                        block_hash,
                        canonical_expirations,
                        merkle_proof_checksum_registry,
                    }),
                    remainder,
                ))
            }
            _ => Err(bytesrepr::Error::Formatting),
        }
    }
}

/// An error that can arise when validating [`BlockExtensions`].
#[derive(Error, Debug, DataSize)]
#[non_exhaustive]
pub enum BlockExtensionsValidationError {
    /// The extensions are for another block.
    #[error("block extensions for block {actual} where {expected} was expected")]
    BlockHashMismatch {
        /// The hash of the block.
        expected: BlockHash,
        /// The block hash in the extensions.
        actual: BlockHash,
    },

    /// Legacy blocks have no extensions.
    #[error("legacy blocks have no extensions")]
    LegacyBlock,

    /// The canonical expirations don't match the block's transactions with a subjective
    /// expiration: one of those has no entry, or there is an entry for a transaction which isn't
    /// in the block or has no subjective expiration.
    #[error(
        "canonical expirations don't match the block's transactions with a subjective expiration"
    )]
    CanonicalExpirationsMismatch,

    /// The key provided in the proof is not a `Key::ChecksumRegistry`.
    #[error("key provided in proof is not a Key::ChecksumRegistry")]
    InvalidKeyType,

    /// An error while computing the state root hash implied by the Merkle proof.
    #[error("failed to compute state root hash implied by proof")]
    TrieMerkleProof(bytesrepr::Error),

    /// The state root hash implied by the Merkle proof doesn't match that in the block.
    #[error("state root hash implied by the Merkle proof doesn't match that in the block")]
    StateRootHashMismatch {
        /// Proof state root hash.
        proof_state_root_hash: Digest,
        /// Block state root hash.
        block_state_root_hash: Digest,
    },

    /// The checksum registry in the proof has no canonical expirations checksum.
    #[error("checksum registry in the proof has no canonical expirations checksum")]
    MissingCanonicalExpirationsChecksum,

    /// An error while computing the checksum of the canonical expirations.
    #[error("failed to compute checksum of the canonical expirations")]
    CanonicalExpirationsChecksum(bytesrepr::Error),

    /// The canonical expirations checksum provided doesn't match one calculated from them.
    #[error(
        "provided canonical expirations checksum doesn't match one calculated from the \
        canonical expirations"
    )]
    CanonicalExpirationsChecksumMismatch {
        /// Computed checksum.
        computed_checksum: Digest,
        /// Value in proof.
        value_in_proof: Digest,
    },
}

#[cfg(test)]
mod tests {
    use std::collections::VecDeque;

    use casper_types::{testing::TestRng, AccessRights, CLValue, URef};

    use super::*;

    #[test]
    fn bytesrepr_roundtrip() {
        let rng = &mut TestRng::new();
        let canonical_expirations = (0..3)
            .map(|_| {
                (
                    TransactionHash::Evm(casper_types::EvmTransactionHash::random(rng)),
                    (Timestamp::random(rng), TimeDiff::from_seconds(60)),
                )
            })
            .collect();
        let block_extensions = BlockExtensions::new(
            BlockHash::random(rng),
            canonical_expirations,
            TrieMerkleProof::new(
                URef::new([255; 32], AccessRights::NONE).into(),
                StoredValue::CLValue(CLValue::from_t(()).unwrap()),
                VecDeque::new(),
            ),
        );
        bytesrepr::test_serialization_roundtrip(&block_extensions);
        // Several in a row decode one after another.
        bytesrepr::test_serialization_roundtrip(&vec![block_extensions.clone(), block_extensions]);
    }

    #[test]
    fn should_reject_unknown_version() {
        let rng = &mut TestRng::new();
        let block_extensions = BlockExtensions::new(
            BlockHash::random(rng),
            CanonicalExpirations::new(),
            TrieMerkleProof::new(
                URef::new([255; 32], AccessRights::NONE).into(),
                StoredValue::CLValue(CLValue::from_t(()).unwrap()),
                VecDeque::new(),
            ),
        );
        let mut bytes = block_extensions.to_bytes().unwrap();
        bytes[0] = V1_TAG + 1;
        assert!(bytesrepr::deserialize::<BlockExtensions>(bytes).is_err());
    }
}
