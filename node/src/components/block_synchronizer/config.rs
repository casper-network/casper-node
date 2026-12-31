use std::str::FromStr;

use datasize::DataSize;
use serde::{Deserialize, Serialize};

use casper_types::TimeDiff;

const DEFAULT_MAX_PARALLEL_TRIE_FETCHES: u32 = 5000;
const DEFAULT_MAX_PARALLEL_HISTORICAL_BLOCKS: u32 = 10;
const DEFAULT_PEER_REFRESH_INTERVAL: &str = "90sec";
const DEFAULT_NEED_NEXT_INTERVAL: &str = "1sec";
const DEFAULT_DISCONNECT_DISHONEST_PEERS_INTERVAL: &str = "10sec";
const DEFAULT_LATCH_RESET_INTERVAL: &str = "5sec";

/// Configuration options for fetching.
#[derive(Copy, Clone, DataSize, Debug, Deserialize, Serialize)]
pub struct Config {
    /// Maximum number of trie nodes to fetch in parallel.
    pub max_parallel_trie_fetches: u32,
    /// Maximum number of historical blocks to sync in parallel.
    #[serde(default = "default_max_parallel_historical_blocks")]
    pub max_parallel_historical_blocks: u32,
    /// Time interval for the node to ask for refreshed peers.
    pub peer_refresh_interval: TimeDiff,
    /// Time interval for the node to check what the block synchronizer needs to acquire next.
    pub need_next_interval: TimeDiff,
    /// Time interval for recurring disconnection of dishonest peers.
    pub disconnect_dishonest_peers_interval: TimeDiff,
    /// Time interval for resetting the latch in block builders.
    pub latch_reset_interval: TimeDiff,
}

fn default_max_parallel_historical_blocks() -> u32 {
    DEFAULT_MAX_PARALLEL_HISTORICAL_BLOCKS
}

impl Default for Config {
    fn default() -> Self {
        Config {
            max_parallel_trie_fetches: DEFAULT_MAX_PARALLEL_TRIE_FETCHES,
            max_parallel_historical_blocks: DEFAULT_MAX_PARALLEL_HISTORICAL_BLOCKS,
            peer_refresh_interval: TimeDiff::from_str(DEFAULT_PEER_REFRESH_INTERVAL).unwrap(),
            need_next_interval: TimeDiff::from_str(DEFAULT_NEED_NEXT_INTERVAL).unwrap(),
            disconnect_dishonest_peers_interval: TimeDiff::from_str(
                DEFAULT_DISCONNECT_DISHONEST_PEERS_INTERVAL,
            )
            .unwrap(),
            latch_reset_interval: TimeDiff::from_str(DEFAULT_LATCH_RESET_INTERVAL).unwrap(),
        }
    }
}
