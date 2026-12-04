use std::{collections::HashMap, time::Duration};

use async_trait::async_trait;
use casper_storage::block_store::types::{BlockExtensions, BlockExtensionsValidationError};
use futures::FutureExt;

use casper_types::{Block, BlockHash};

use crate::{
    components::fetcher::{
        metrics::Metrics, FetchItem, Fetcher, ItemFetcher, ItemHandle, StoringState, Tag,
    },
    effect::{requests::StorageRequest, EffectBuilder},
    types::NodeId,
};

impl FetchItem for BlockExtensions {
    type Id = BlockHash;
    type ValidationError = BlockExtensionsValidationError;
    type ValidationMetadata = Block;

    const TAG: Tag = Tag::BlockExtensions;

    fn fetch_id(&self) -> Self::Id {
        *self.block_hash()
    }

    fn validate(&self, block: &Block) -> Result<(), Self::ValidationError> {
        self.verify(block)
    }
}

#[async_trait]
impl ItemFetcher<BlockExtensions> for Fetcher<BlockExtensions> {
    const SAFE_TO_RESPOND_TO_ALL: bool = false;

    fn item_handles(
        &mut self,
    ) -> &mut HashMap<BlockHash, HashMap<NodeId, ItemHandle<BlockExtensions>>> {
        &mut self.item_handles
    }

    fn metrics(&mut self) -> &Metrics {
        &self.metrics
    }

    fn peer_timeout(&self) -> Duration {
        self.get_from_peer_timeout
    }

    async fn get_locally<REv: From<StorageRequest> + Send>(
        effect_builder: EffectBuilder<REv>,
        id: BlockHash,
    ) -> Option<BlockExtensions> {
        effect_builder.get_block_extensions_from_storage(id).await
    }

    fn put_to_storage<'a, REv: From<StorageRequest> + Send>(
        effect_builder: EffectBuilder<REv>,
        item: BlockExtensions,
    ) -> StoringState<'a, BlockExtensions> {
        StoringState::Enqueued(
            effect_builder
                .put_block_extensions_to_storage(Box::new(item))
                .map(|_| ())
                .boxed(),
        )
    }

    async fn announce_fetched_new_item<REv: Send>(
        _effect_builder: EffectBuilder<REv>,
        _item: BlockExtensions,
        _peer: NodeId,
    ) {
    }
}
