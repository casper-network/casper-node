#[cfg(test)]
mod tests;

use std::{
    cmp::Ord,
    fmt::{Display, Formatter},
};

use datasize::DataSize;
use tracing::debug;

use casper_storage::block_store::types::{
    has_subjective_expiration, ApprovalsHashes, BlockExtensions,
};
use casper_types::{TransactionHash, TransactionId};

use super::block_acquisition::Acceptance;

#[derive(Clone, Copy, PartialEq, Eq, DataSize, Debug)]
pub(crate) enum Error {
    AcquisitionByIdNotPossible,
    EncounteredNonVacantTransactionState,
    MissingBlockExtensions,
}

impl Display for Error {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        match self {
            Error::AcquisitionByIdNotPossible => write!(f, "acquisition by id is not possible"),
            Error::EncounteredNonVacantTransactionState => {
                write!(f, "encountered non vacant transaction state")
            }
            Error::MissingBlockExtensions => {
                write!(
                    f,
                    "missing extensions of block with transactions with a subjective expiration"
                )
            }
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq, DataSize, Debug)]
pub(super) enum TransactionIdentifier {
    ByHash(TransactionHash),
    ById(TransactionId),
}

#[derive(Clone, PartialEq, Eq, DataSize, Debug)]
pub(super) enum TransactionAcquisition {
    ByHash(Acquisition<TransactionHash>),
    ById(Acquisition<TransactionId>),
}

impl TransactionAcquisition {
    pub(super) fn new_by_hash(
        transaction_hashes: Vec<TransactionHash>,
        need_execution_result: bool,
    ) -> Self {
        TransactionAcquisition::ByHash(Acquisition::new(transaction_hashes, need_execution_result))
    }

    /// Returns `true` if the transactions are still to be acquired by hash, include transactions
    /// with a subjective expiration, and the block's extensions, holding the timestamps and TTLs
    /// those transactions were included with, have not been acquired yet.
    pub(super) fn needs_block_extensions(&self) -> bool {
        match self {
            TransactionAcquisition::ByHash(acquisition) => acquisition.needs_block_extensions(),
            TransactionAcquisition::ById(_) => false,
        }
    }

    /// Records that the block's extensions, which must already have been verified against the
    /// block and stored, have been acquired.
    pub(super) fn apply_block_extensions(
        &mut self,
        _block_extensions: &BlockExtensions,
    ) -> Result<(), Error> {
        match self {
            TransactionAcquisition::ByHash(acquisition) => {
                acquisition.has_block_extensions = true;
                Ok(())
            }
            TransactionAcquisition::ById(_) => {
                debug!("TransactionAcquisition: attempt to apply block extensions on a transaction acquired by ID");
                Err(Error::AcquisitionByIdNotPossible)
            }
        }
    }

    pub(super) fn apply_transaction(
        &mut self,
        transaction_id: TransactionId,
    ) -> Option<Acceptance> {
        match self {
            TransactionAcquisition::ByHash(acquisition) => {
                acquisition.apply_transaction(transaction_id.transaction_hash())
            }
            TransactionAcquisition::ById(acquisition) => {
                acquisition.apply_transaction(transaction_id)
            }
        }
    }

    pub(super) fn apply_approvals_hashes(
        &mut self,
        approvals_hashes: &ApprovalsHashes,
    ) -> Result<(), Error> {
        let new_acquisition = match self {
            TransactionAcquisition::ByHash(acquisition) => {
                // The block's extensions are acquired first, so that by the time its transactions
                // are, this node records the timestamps and TTLs its transactions with a subjective
                // expiration were included with.
                if acquisition.needs_block_extensions() {
                    return Err(Error::MissingBlockExtensions);
                }
                let mut new_txn_ids = vec![];
                for ((transaction_hash, txn_state), approvals_hash) in acquisition
                    .inner
                    .drain(..)
                    .zip(approvals_hashes.approvals_hashes())
                {
                    if !matches!(txn_state, TransactionState::Vacant) {
                        return Err(Error::EncounteredNonVacantTransactionState);
                    };
                    let txn_id = TransactionId::new(transaction_hash, approvals_hash);
                    new_txn_ids.push((txn_id, TransactionState::Vacant));
                }

                TransactionAcquisition::ById(Acquisition {
                    inner: new_txn_ids,
                    need_execution_result: acquisition.need_execution_result,
                    has_block_extensions: acquisition.has_block_extensions,
                })
            }
            TransactionAcquisition::ById(_) => {
                debug!("TransactionAcquisition: attempt to apply approvals hashes on a transaction acquired by ID");
                return Err(Error::AcquisitionByIdNotPossible);
            }
        };

        *self = new_acquisition;
        Ok(())
    }

    pub(super) fn needs_transaction(&self) -> bool {
        match self {
            TransactionAcquisition::ByHash(acq) => acq.needs_transaction().is_some(),
            TransactionAcquisition::ById(acq) => acq.needs_transaction().is_some(),
        }
    }

    pub(super) fn next_needed_transaction(&self) -> Option<TransactionIdentifier> {
        match self {
            TransactionAcquisition::ByHash(acq) => {
                acq.needs_transaction().map(TransactionIdentifier::ByHash)
            }
            TransactionAcquisition::ById(acq) => {
                acq.needs_transaction().map(TransactionIdentifier::ById)
            }
        }
    }
}

impl Acquisition<TransactionHash> {
    fn needs_block_extensions(&self) -> bool {
        !self.has_block_extensions
            && self
                .inner
                .iter()
                .any(|(transaction_hash, _)| has_subjective_expiration(transaction_hash))
    }
}

#[derive(Clone, Copy, PartialEq, Eq, DataSize, Debug, Default)]
pub(super) enum TransactionState {
    #[default]
    Vacant,
    HaveTransactionBody,
}

#[derive(Clone, PartialEq, Eq, DataSize, Debug)]
pub(super) struct Acquisition<T> {
    inner: Vec<(T, TransactionState)>,
    need_execution_result: bool,
    /// Whether the block's extensions have been acquired.
    has_block_extensions: bool,
}

impl<T: Copy + Ord> Acquisition<T> {
    fn new(txn_identifiers: Vec<T>, need_execution_result: bool) -> Self {
        let inner = txn_identifiers
            .into_iter()
            .map(|txn_identifier| (txn_identifier, TransactionState::Vacant))
            .collect();
        Acquisition {
            inner,
            need_execution_result,
            has_block_extensions: false,
        }
    }

    fn apply_transaction(&mut self, transaction_identifier: T) -> Option<Acceptance> {
        for item in self.inner.iter_mut() {
            if item.0 == transaction_identifier {
                match item.1 {
                    TransactionState::Vacant => {
                        item.1 = TransactionState::HaveTransactionBody;
                        return Some(Acceptance::NeededIt);
                    }
                    TransactionState::HaveTransactionBody => return Some(Acceptance::HadIt),
                }
            }
        }
        None
    }

    fn needs_transaction(&self) -> Option<T> {
        self.inner
            .iter()
            .find_map(|(txn_identifier, state)| match state {
                TransactionState::Vacant => Some(*txn_identifier),
                TransactionState::HaveTransactionBody => None,
            })
    }
}
