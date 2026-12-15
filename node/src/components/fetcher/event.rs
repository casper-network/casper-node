use std::fmt::{self, Debug, Display, Formatter};

use bincode::Options;
use serde::Serialize;
use tracing::error;

use casper_types::Transaction;

use super::{FetchItem, FetchResponder, FetchResponse};
use crate::{
    effect::{announcements::TransactionAcceptorAnnouncement, requests::FetcherRequest},
    types::NodeId,
    utils::{stacked_serde::StackedDeserialize, Source},
};

/// `Fetcher` events.
#[derive(Debug, Serialize)]
pub(crate) enum Event<T: FetchItem> {
    /// The initiating event to fetch an item by its id.
    Fetch(FetcherRequest<T>),
    /// The result of the `Fetcher` getting a item from the storage component.  If the
    /// result is `None`, the item should be requested from the peer.
    GetLocallyResult {
        id: T::Id,
        peer: NodeId,
        validation_metadata: Box<T::ValidationMetadata>,
        maybe_item: Option<Box<T>>,
        responder: FetchResponder<T>,
    },
    /// An announcement from a different component that we have accepted and stored the given item.
    GotRemotely { item: Box<T>, source: Source },
    /// The result of putting the item to storage.
    PutToStorage { item: Box<T>, peer: NodeId },
    /// A different component rejected an item.
    GotInvalidRemotely { id: T::Id, source: Source },
    /// An item was not available on the remote peer.
    AbsentRemotely { id: T::Id, peer: NodeId },
    /// An item was available on the remote peer, but it chose to not provide it.
    RejectedRemotely { id: T::Id, peer: NodeId },
    /// The timeout has elapsed and we should clean up state.
    TimeoutPeer { id: T::Id, peer: NodeId },
}

impl<T: FetchItem> Event<T> {
    pub(crate) fn from_get_response_serialized_item(
        peer: NodeId,
        serialized_item: &[u8],
    ) -> Option<Self> {
        let response = bincode::DefaultOptions::new()
            .with_fixint_encoding()
            .allow_trailing_bytes()
            .deserialize_seed(
                StackedDeserialize::<FetchResponse<T, T::Id>>::new(),
                serialized_item,
            );
        match response {
            Ok(FetchResponse::Fetched(item)) => Some(Event::GotRemotely {
                item: Box::new(item),
                source: Source::Peer(peer),
            }),
            Ok(FetchResponse::NotFound(id)) => Some(Event::AbsentRemotely { id, peer }),
            Ok(FetchResponse::NotProvided(id)) => Some(Event::RejectedRemotely { id, peer }),
            Err(error) => {
                error!("failed to decode {:?} from {}: {:?}", T::TAG, peer, error);
                None
            }
        }
    }
}

impl<T: FetchItem> From<FetcherRequest<T>> for Event<T> {
    fn from(fetcher_request: FetcherRequest<T>) -> Self {
        Event::Fetch(fetcher_request)
    }
}

// A transaction fetcher knows how to update its state if transactions are coming in via the
// transaction acceptor.
impl From<TransactionAcceptorAnnouncement> for Event<Transaction> {
    fn from(announcement: TransactionAcceptorAnnouncement) -> Self {
        match announcement {
            TransactionAcceptorAnnouncement::AcceptedNewTransaction {
                transaction,
                source,
                ..
            } => Event::GotRemotely {
                item: Box::new((*transaction).clone()),
                source,
            },
            TransactionAcceptorAnnouncement::InvalidTransaction {
                transaction,
                source,
            } => Event::GotInvalidRemotely {
                id: transaction.fetch_id(),
                source,
            },
        }
    }
}

impl<T: FetchItem> Display for Event<T> {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> fmt::Result {
        match self {
            Event::Fetch(FetcherRequest { id, .. }) => {
                write!(formatter, "request to fetch item at hash {}", id)
            }
            Event::GetLocallyResult { id, maybe_item, .. } => {
                if maybe_item.is_some() {
                    write!(formatter, "got {} from storage", id)
                } else {
                    write!(formatter, "failed to fetch {} from storage", id)
                }
            }
            Event::GotRemotely { item, source } => {
                write!(formatter, "got {} from {}", item.fetch_id(), source)
            }
            Event::GotInvalidRemotely { id, source } => {
                write!(formatter, "invalid item {} from {}", id, source)
            }
            Event::TimeoutPeer { id, peer } => write!(
                formatter,
                "check get from peer timeout for {} with {}",
                id, peer
            ),
            Event::AbsentRemotely { id, peer } => {
                write!(formatter, "item {} was not available on {}", id, peer)
            }
            Event::RejectedRemotely { id, peer } => {
                write!(
                    formatter,
                    "request to fetch item {} was rejected by {}",
                    id, peer
                )
            }
            Event::PutToStorage { item, .. } => {
                write!(formatter, "item {} was put to storage", item.fetch_id())
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use casper_types::{
        bytesrepr::Bytes,
        execution::{
            execution_result_v1::{ExecutionEffect, TransformKindV1, TransformV1},
            ExecutionResult, ExecutionResultV1,
        },
        BlockHash, CLType, CLValue, Deploy, DeployHash, DeployHeader, Digest, ExecutableDeployItem,
        PublicKey, RuntimeArgs, TimeDiff, Timestamp, U512,
    };

    use super::*;
    use crate::types::{
        BlockExecutionResultsOrChunk, BlockExecutionResultsOrChunkId, LegacyDeploy, NodeId,
    };

    fn nested_option_cl_type(depth: usize) -> CLType {
        let mut cl_type = CLType::Bool;
        for _ in 0..depth {
            cl_type = CLType::Option(Box::new(cl_type));
        }
        cl_type
    }

    fn serialized_legacy_deploy_response_with_cl_type_depth(depth: usize) -> Vec<u8> {
        let cl_value = CLValue::from_components(nested_option_cl_type(depth), Vec::new());
        let mut args = RuntimeArgs::new();
        args.insert_cl_value("x", cl_value).unwrap();

        let session = ExecutableDeployItem::ModuleBytes {
            module_bytes: Bytes::new(),
            args,
        };
        let payment = ExecutableDeployItem::ModuleBytes {
            module_bytes: Bytes::new(),
            args: RuntimeArgs::new(),
        };
        let header = DeployHeader::new(
            PublicKey::System,
            Timestamp::now(),
            TimeDiff::from_seconds(3600),
            1,
            Digest::hash(b"fetch-response-regression-body"),
            Vec::new(),
            "casper-net-1".to_string(),
        );
        let deploy = Deploy::new(
            DeployHash::new(Digest::hash(b"fetch-response-regression")),
            header,
            payment,
            session,
        );
        let response: FetchResponse<LegacyDeploy, DeployHash> =
            FetchResponse::Fetched(LegacyDeploy::from(deploy));

        bincode::serialize(&response).expect("should serialize fetch response")
    }

    fn serialized_block_execution_results_response_with_cl_type_depth(depth: usize) -> Vec<u8> {
        let cl_value = CLValue::from_components(nested_option_cl_type(depth), Vec::new());
        let execution_result = ExecutionResult::V1(ExecutionResultV1::Success {
            effect: ExecutionEffect {
                operations: Vec::new(),
                transforms: vec![TransformV1 {
                    key: "fetch-response-regression".to_string(),
                    transform: TransformKindV1::WriteCLValue(cl_value),
                }],
            },
            transfers: Vec::new(),
            cost: U512::from(0),
        });
        let block_execution_results = BlockExecutionResultsOrChunk::new(
            BlockHash::new(Digest::hash(b"block-execution-results-regression")),
            0,
            vec![execution_result],
        )
        .expect("should construct block execution results");
        let response: FetchResponse<BlockExecutionResultsOrChunk, BlockExecutionResultsOrChunkId> =
            FetchResponse::Fetched(block_execution_results);

        bincode::serialize(&response).expect("should serialize fetch response")
    }

    #[test]
    fn rejects_legacy_deploy_fetch_response_with_overdeep_cl_type() {
        let serialized_item = serialized_legacy_deploy_response_with_cl_type_depth(64);
        let mut rng = crate::new_rng();
        let peer = NodeId::random(&mut rng);

        let event = Event::<LegacyDeploy>::from_get_response_serialized_item(
            peer,
            serialized_item.as_slice(),
        );

        assert!(
            event.is_none(),
            "over-depth CLType in a peer fetch response should be rejected"
        );
    }

    #[test]
    fn rejects_block_execution_results_fetch_response_with_overdeep_cl_type() {
        let serialized_item = serialized_block_execution_results_response_with_cl_type_depth(64);
        let mut rng = crate::new_rng();
        let peer = NodeId::random(&mut rng);

        let event = Event::<BlockExecutionResultsOrChunk>::from_get_response_serialized_item(
            peer,
            serialized_item.as_slice(),
        );

        assert!(
            event.is_none(),
            "over-depth CLType in a block execution results fetch response should be rejected"
        );
    }
}
