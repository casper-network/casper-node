use crate::types::{AccountAddress, DataSize, NonceMismatch};
use casper_types::{FinalitySignatureId, InvalidTransaction, Timestamp, TransactionHash};

#[derive(DataSize, Debug, Clone)]
pub(crate) enum InvalidProposalError {
    Appendable(String),
    InvalidTransaction(String),
    AncestorTransactionReplay {
        replayed_transaction_hash: TransactionHash,
    },
    UnfetchedTransaction {
        transaction_hash: TransactionHash,
    },
    RewardSignaturesMissingCitedBlock {
        cited_block_height: u64,
    },
    RewardSignatureReplay {
        cited_block_height: u64,
    },
    InvalidFinalitySignature(FinalitySignatureId),
    ExceedsLaneLimit {
        lane_id: u8,
    },
    UnsupportedLane,
    InvalidGasPrice {
        proposed_gas_price: u8,
        current_gas_price: u8,
    },
    InvalidApprovalsHash(String),
    CompetingApprovals {
        transaction_hash: TransactionHash,
    },
    MissingCanonicalExpiration {
        transaction_hash: TransactionHash,
    },
    UnexpectedCanonicalExpirations,
    /// A transaction in the proposal with a subjective expiration is valid with the timestamp and
    /// TTL it is proposed with, but has expired by the ones this node records for it.
    ///
    /// Such transactions carry no timestamp or TTL in their signed payload, and each node records
    /// its own, from when it first learned about the transaction, so honest nodes can disagree
    /// about this. See [`InvalidProposalError::is_subjective`].
    SubjectivelyExpiredTransaction {
        transaction_hash: TransactionHash,
        /// When the transaction expired by this node's record.
        expired_at: Timestamp,
    },
    /// As [`InvalidProposalError::SubjectivelyExpiredTransaction`], but the transaction expired
    /// longer ago than honest nodes' records differ by.
    ExpiredTransactionBeyondGracePeriod {
        transaction_hash: TransactionHash,
        /// When the transaction expired by this node's record.
        expired_at: Timestamp,
    },
    /// A transaction in the proposal refers to an account (e.g. as sender or authority) which is
    /// already in flight: referred to by a transaction this node considers in flight, or by an
    /// earlier transaction in the same proposal, which would be in flight alongside it. An account
    /// may be referred to by only one in-flight transaction at a time.
    ///
    /// Which transactions are in flight is this node's own view, so the proposal is rejected
    /// without treating the proposer as misbehaving. See [`InvalidProposalError::is_subjective`].
    ReservationConflict {
        transaction_hash: TransactionHash,
        account: AccountAddress,
        reserved_by: TransactionHash,
    },
    /// A transaction in the proposal is already in flight, held for another proposal or a
    /// finalized block, with another timestamp. At most one of the blocks including it can be
    /// finalized, so this node accepts only one of them while the transaction is in flight: until
    /// the block it is held for has executed, or has been abandoned.
    ///
    /// Which transactions are in flight is this node's own view, so the proposal is rejected
    /// without treating the proposer as misbehaving. See [`InvalidProposalError::is_subjective`].
    TransactionInFlight {
        transaction_hash: TransactionHash,
        /// The timestamp of the block this node holds the transaction for.
        held_for: Timestamp,
    },
    /// This node could not read the nonces of the accounts an EVM transaction in the proposal
    /// consumes nonces of, so could not check them.
    EvmNonceUnavailable {
        transaction_hash: TransactionHash,
    },
    /// An EVM transaction in the proposal does not consume its accounts' next nonces.
    InvalidEvmNonce {
        transaction_hash: TransactionHash,
        mismatch: NonceMismatch,
    },
    UnableToFetch,
    FailedFetcherValidation,
    UnexpectedFetchStatus,
    FetchedIncorrectTransactionById {
        expected_transaction_hash: TransactionHash,
        actual_transaction_hash: TransactionHash,
    },
    TransactionFetchingAborted,
    FetcherError(String),
    FinalitySignatureFetchingAborted,
    TransactionReplayPreviousEra {
        transaction_era_id: u64,
        proposed_block_era_id: u64,
    },
}

impl InvalidProposalError {
    /// Returns `true` if the proposal is invalid only by this node's subjective view, which an
    /// honest proposer can legitimately disagree with, so that the proposal doesn't show the
    /// proposer or the sender to be misbehaving.
    pub(crate) fn is_subjective(&self) -> bool {
        match self {
            InvalidProposalError::SubjectivelyExpiredTransaction { .. }
            | InvalidProposalError::ReservationConflict { .. }
            | InvalidProposalError::TransactionInFlight { .. }
            | InvalidProposalError::EvmNonceUnavailable { .. } => true,
            InvalidProposalError::Appendable(_)
            | InvalidProposalError::InvalidTransaction(_)
            | InvalidProposalError::AncestorTransactionReplay { .. }
            | InvalidProposalError::UnfetchedTransaction { .. }
            | InvalidProposalError::RewardSignaturesMissingCitedBlock { .. }
            | InvalidProposalError::RewardSignatureReplay { .. }
            | InvalidProposalError::InvalidFinalitySignature(_)
            | InvalidProposalError::ExceedsLaneLimit { .. }
            | InvalidProposalError::UnsupportedLane
            | InvalidProposalError::InvalidGasPrice { .. }
            | InvalidProposalError::InvalidApprovalsHash(_)
            | InvalidProposalError::CompetingApprovals { .. }
            | InvalidProposalError::MissingCanonicalExpiration { .. }
            | InvalidProposalError::UnexpectedCanonicalExpirations
            | InvalidProposalError::ExpiredTransactionBeyondGracePeriod { .. }
            | InvalidProposalError::InvalidEvmNonce { .. }
            | InvalidProposalError::UnableToFetch
            | InvalidProposalError::FailedFetcherValidation
            | InvalidProposalError::UnexpectedFetchStatus
            | InvalidProposalError::FetchedIncorrectTransactionById { .. }
            | InvalidProposalError::TransactionFetchingAborted
            | InvalidProposalError::FetcherError(_)
            | InvalidProposalError::FinalitySignatureFetchingAborted
            | InvalidProposalError::TransactionReplayPreviousEra { .. } => false,
        }
    }
}

impl From<crate::types::appendable_block::AddError> for Box<InvalidProposalError> {
    fn from(appendable_block_error: crate::types::appendable_block::AddError) -> Self {
        Box::new(InvalidProposalError::Appendable(format!(
            "{}",
            appendable_block_error
        )))
    }
}

impl From<InvalidTransaction> for Box<InvalidProposalError> {
    fn from(invalid_transaction: InvalidTransaction) -> Self {
        Box::new(InvalidProposalError::InvalidTransaction(format!(
            "{}",
            invalid_transaction
        )))
    }
}
