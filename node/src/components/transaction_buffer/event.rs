use std::{
    collections::BTreeMap,
    fmt::{self, Display, Formatter},
    sync::Arc,
};

use datasize::DataSize;
use derive_more::From;

use casper_types::{
    evm, Block, BlockV2, EraId, TimeDiff, Timestamp, Transaction, TransactionHash, TransactionId,
};

use crate::{
    components::consensus::{ClContext, ProposedBlock},
    effect::{requests::TransactionBufferRequest, Responder},
    types::{
        appendable_block::AppendableBlock, AccountAddress, FinalizedBlock, InvalidProposalError,
        ProposedReservations, TransactionReservation,
    },
};

use super::evm_nonce_cache::ExecutedTip;

/// The EVM nonces an executed block wrote, by account, or `None` if they are unknown.
pub(crate) type EvmNonceWrites = Option<BTreeMap<evm::Address, u64>>;

/// The nonce of each account read from global state at an executed block, or `None` for an
/// account whose nonce could not be read.
pub(crate) type FetchedNonces = Vec<(AccountAddress, Option<u64>)>;

/// An ongoing check of a proposed block's reservations and EVM nonces.
#[derive(Debug, DataSize)]
pub(crate) struct ProposalCheck {
    /// The timestamp of the proposed block.
    pub(super) timestamp: Timestamp,
    /// The height of the proposed block.
    pub(super) height: u64,
    pub(super) reservations: ProposedReservations,
    /// All the transactions of the proposed block, held once it passes the check.
    pub(super) transaction_hashes: Vec<TransactionHash>,
    /// The transactions whose reservations this check took, to be given up if it fails.
    pub(super) taken: Vec<TransactionHash>,
    /// The transactions this check put on hold for the proposed block, to be released if it fails.
    pub(super) held: Vec<TransactionHash>,
    /// How often the check has been restarted.
    pub(super) attempt: u8,
    pub(super) responder: Responder<Result<(), Box<InvalidProposalError>>>,
}

#[derive(Debug, From, DataSize)]
pub(crate) enum Event {
    Initialize(Vec<Block>),
    #[from]
    Request(TransactionBufferRequest),
    ReceiveTransactionGossiped(TransactionId),
    /// A gossiped transaction read from storage, with the timestamp and TTL this node records for
    /// it if subjective expiration applies.
    StoredTransaction(
        TransactionId,
        Option<Box<Transaction>>,
        Option<(Timestamp, TimeDiff)>,
    ),
    BlockProposed(Box<ProposedBlock<ClContext>>),
    /// A block has executed, or been stored by the block accumulator, with the nonces it wrote
    /// if known.
    Block(Arc<BlockV2>, EvmNonceWrites),
    VersionedBlock(Arc<Block>),
    BlockFinalized(Box<FinalizedBlock>),
    Expire,
    UpdateEraGasPrice(EraId, u8),
    GetGasPriceResult(
        Option<u8>,
        EraId,
        Timestamp,
        Timestamp,
        Responder<AppendableBlock>,
    ),
    /// The reservations of transactions of a proposed or finalized block which the buffer held no
    /// body of, read from storage so that they can be recorded.
    TransactionsToReserveLoaded {
        proposal_timestamp: Timestamp,
        /// The height of the block, if it is finalized.
        finalized_height: Option<u64>,
        reservations: Vec<TransactionReservation>,
    },
    /// Nonces read from global state for proposing a block.
    AppendableBlockEvmNoncesFetched {
        tip: ExecutedTip,
        nonces: FetchedNonces,
        timestamp: Timestamp,
        era_id: EraId,
        request_expiry: Timestamp,
        responder: Responder<AppendableBlock>,
    },
    /// Nonces read from global state for checking a proposed block.
    ProposalEvmNoncesFetched {
        tip: ExecutedTip,
        nonces: FetchedNonces,
        check: Box<ProposalCheck>,
    },
}

impl Display for Event {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> fmt::Result {
        match self {
            Event::Initialize(blocks) => {
                write!(formatter, "initialize, {} blocks", blocks.len())
            }
            Event::Request(TransactionBufferRequest::GetAppendableBlock { .. }) => {
                write!(formatter, "get appendable block request")
            }
            Event::Request(TransactionBufferRequest::CheckEvmNonces { .. }) => {
                write!(formatter, "check proposed EVM nonces request")
            }
            Event::ReceiveTransactionGossiped(transaction_id) => {
                write!(formatter, "receive transaction gossiped {}", transaction_id)
            }
            Event::StoredTransaction(transaction_id, maybe_transaction, _) => {
                write!(
                    formatter,
                    "{} stored: {:?}",
                    transaction_id,
                    maybe_transaction.is_some()
                )
            }
            Event::BlockProposed(_) => {
                write!(formatter, "proposed block")
            }
            Event::BlockFinalized(finalized_block) => {
                write!(
                    formatter,
                    "finalized block at height {}",
                    finalized_block.height
                )
            }
            Event::Block(..) => {
                write!(formatter, "block")
            }
            Event::VersionedBlock(_) => {
                write!(formatter, "versioned block")
            }
            Event::Expire => {
                write!(formatter, "expire transactions")
            }
            Event::UpdateEraGasPrice(era_id, next_era_gas_price) => {
                write!(
                    formatter,
                    "gas price {} for era {}",
                    next_era_gas_price, era_id
                )
            }
            Event::GetGasPriceResult(_, era_id, _, _, _) => {
                write!(formatter, "retrieving gas price for era {}", era_id)
            }
            Event::TransactionsToReserveLoaded { reservations, .. } => {
                write!(
                    formatter,
                    "{} transaction reservations loaded to record",
                    reservations.len()
                )
            }
            Event::AppendableBlockEvmNoncesFetched { nonces, .. } => {
                write!(
                    formatter,
                    "{} EVM nonces fetched for proposing",
                    nonces.len()
                )
            }
            Event::ProposalEvmNoncesFetched { nonces, .. } => {
                write!(
                    formatter,
                    "{} EVM nonces fetched for checking a proposed block",
                    nonces.len()
                )
            }
        }
    }
}
