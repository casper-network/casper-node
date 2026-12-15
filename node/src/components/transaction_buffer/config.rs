use datasize::DataSize;
use serde::{Deserialize, Serialize};

use casper_types::TimeDiff;

use super::evm_nonce_cache::{EvmNonceCacheEvictionPolicy, DEFAULT_EVM_NONCE_CACHE_CAPACITY};

const DEFAULT_EXPIRY_CHECK_INTERVAL: &str = "1min";

#[derive(Copy, Clone, DataSize, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    /// The interval of checking for expired transactions.
    pub expiry_check_interval: TimeDiff,
    /// The number of EVM accounts whose nonces are cached.
    #[serde(default = "default_evm_nonce_cache_capacity")]
    pub evm_nonce_cache_capacity: usize,
    /// Which cached EVM account nonce is evicted when the cache is full.
    #[serde(default)]
    pub evm_nonce_cache_eviction_policy: EvmNonceCacheEvictionPolicy,
}

fn default_evm_nonce_cache_capacity() -> usize {
    DEFAULT_EVM_NONCE_CACHE_CAPACITY
}

impl Config {
    /// Returns the interval of checking for expired transactions.
    pub fn expiry_check_interval(&self) -> TimeDiff {
        self.expiry_check_interval
    }
}

impl Default for Config {
    fn default() -> Self {
        Config {
            expiry_check_interval: DEFAULT_EXPIRY_CHECK_INTERVAL.parse().unwrap(),
            evm_nonce_cache_capacity: DEFAULT_EVM_NONCE_CACHE_CAPACITY,
            evm_nonce_cache_eviction_policy: EvmNonceCacheEvictionPolicy::default(),
        }
    }
}
