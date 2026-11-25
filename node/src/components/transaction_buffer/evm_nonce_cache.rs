//! A cache of account nonces in the state of the highest executed block.

use std::collections::{BTreeMap, BTreeSet, HashMap};

use crate::types::AccountAddress;

use datasize::DataSize;
use serde::{Deserialize, Serialize};
use tracing::debug;

use casper_types::Digest;

/// The default number of EVM accounts whose nonces are cached.
pub(crate) const DEFAULT_EVM_NONCE_CACHE_CAPACITY: usize = 1000;

/// Which cached EVM account nonce is evicted when the cache is full.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default, DataSize, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum EvmNonceCacheEvictionPolicy {
    /// Evict the nonce read or written least recently.
    #[default]
    LeastRecentlyRead,
}

/// The highest executed block, whose state the cached nonces are in.
#[derive(Clone, Copy, PartialEq, Eq, Debug, DataSize)]
pub(crate) struct ExecutedTip {
    pub(crate) height: u64,
    pub(crate) state_root_hash: Digest,
}

#[derive(Clone, Copy, Debug, DataSize)]
struct Entry {
    nonce: u64,
    /// When the entry was last read or written, as a value of `EvmNonceCache::recency_counter`.
    last_used: u64,
}

/// Account nonces in the state of the highest executed block.
///
/// The cache follows the chain as blocks execute: the nonces a block wrote are applied to it. If
/// they are unknown, or a block is skipped, it is cleared. Nonces not cached are read from global
/// state at [`EvmNonceCache::tip`] and inserted with [`EvmNonceCache::insert_fetched`].
#[derive(DataSize, Debug)]
pub(crate) struct EvmNonceCache {
    capacity: usize,
    eviction_policy: EvmNonceCacheEvictionPolicy,
    tip: Option<ExecutedTip>,
    entries: HashMap<AccountAddress, Entry>,
    /// The cached accounts by `Entry::last_used`.
    recency: BTreeMap<u64, AccountAddress>,
    recency_counter: u64,
}

impl EvmNonceCache {
    /// Returns an empty cache holding at most `capacity` nonces, with no executed block.
    pub(crate) fn new(capacity: usize, eviction_policy: EvmNonceCacheEvictionPolicy) -> Self {
        EvmNonceCache {
            capacity,
            eviction_policy,
            tip: None,
            entries: HashMap::new(),
            recency: BTreeMap::new(),
            recency_counter: 0,
        }
    }

    /// The highest executed block, if known.
    pub(crate) fn tip(&self) -> Option<ExecutedTip> {
        self.tip
    }

    /// The number of cached nonces.
    pub(crate) fn len(&self) -> usize {
        self.entries.len()
    }

    /// Sets the highest executed block, clearing the cache.
    pub(crate) fn reset_tip(&mut self, tip: ExecutedTip) {
        self.clear();
        self.tip = Some(tip);
    }

    /// Returns the cached nonce of `account`.
    pub(crate) fn get(&mut self, account: &AccountAddress) -> Option<u64> {
        let entry = self.entries.get(account).copied()?;
        self.touch(*account, entry);
        Some(entry.nonce)
    }

    /// Returns the given accounts whose nonces are not cached, in ascending order and without
    /// duplicates.
    pub(crate) fn missing<'a>(
        &self,
        accounts: impl IntoIterator<Item = &'a AccountAddress>,
    ) -> Vec<AccountAddress> {
        accounts
            .into_iter()
            .filter(|account| !self.entries.contains_key(*account))
            .copied()
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect()
    }

    /// Caches nonces read from global state at `tip`.
    ///
    /// Returns `false`, caching nothing, if `tip` is no longer the highest executed block: a block
    /// executed while the nonces were being read.
    pub(crate) fn insert_fetched(
        &mut self,
        tip: ExecutedTip,
        nonces: impl IntoIterator<Item = (AccountAddress, u64)>,
    ) -> bool {
        if self.tip != Some(tip) {
            debug!(
                ?tip, current_tip = ?self.tip,
                "TransactionBuffer: discarding EVM nonces read at a superseded block"
            );
            return false;
        }
        for (account, nonce) in nonces {
            self.put(account, nonce);
        }
        true
    }

    /// Moves the cache to the state after the block `tip` executed, which wrote `writes`, or
    /// `None` if they are unknown.
    ///
    /// The cache is cleared unless `tip` is the child of the current tip and `writes` are known. A
    /// block no higher than the current tip is ignored.
    pub(crate) fn apply_executed_block(
        &mut self,
        tip: ExecutedTip,
        writes: Option<impl IntoIterator<Item = (AccountAddress, u64)>>,
    ) {
        let follows_tip = match self.tip {
            Some(current) if tip.height <= current.height => {
                debug!(
                    ?tip, current_tip = ?current,
                    "TransactionBuffer: ignoring EVM nonces of block not above highest executed"
                );
                return;
            }
            Some(current) => current.height.checked_add(1) == Some(tip.height),
            None => false,
        };
        match writes {
            Some(writes) if follows_tip => {
                for (account, nonce) in writes {
                    self.put(account, nonce);
                }
            }
            _ => {
                debug!(
                    ?tip,
                    "TransactionBuffer: clearing EVM nonce cache, block's nonce writes unknown"
                );
                self.clear();
            }
        }
        self.tip = Some(tip);
    }

    fn clear(&mut self) {
        self.entries.clear();
        self.recency.clear();
    }

    fn tick(&mut self) -> u64 {
        self.recency_counter += 1;
        self.recency_counter
    }

    /// Marks `account`'s cached `entry` as just used.
    fn touch(&mut self, account: AccountAddress, mut entry: Entry) {
        let _ = self.recency.remove(&entry.last_used);
        entry.last_used = self.tick();
        let _ = self.recency.insert(entry.last_used, account);
        let _ = self.entries.insert(account, entry);
    }

    /// Caches `nonce` for `account`, evicting another nonce if the cache is full.
    fn put(&mut self, account: AccountAddress, nonce: u64) {
        if self.capacity == 0 {
            return;
        }
        if let Some(previous) = self.entries.get(&account).copied() {
            self.touch(account, Entry { nonce, ..previous });
            return;
        }
        while self.entries.len() >= self.capacity {
            self.evict();
        }
        let last_used = self.tick();
        let _ = self.recency.insert(last_used, account);
        let _ = self.entries.insert(account, Entry { nonce, last_used });
    }

    fn evict(&mut self) {
        match self.eviction_policy {
            EvmNonceCacheEvictionPolicy::LeastRecentlyRead => {
                if let Some((_, account)) = self.recency.pop_first() {
                    let _ = self.entries.remove(&account);
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use casper_types::evm;

    use super::*;

    fn address(byte: u8) -> AccountAddress {
        AccountAddress::Evm(evm::Address::new([byte; evm::ADDRESS_LENGTH]))
    }

    fn no_writes() -> Option<Vec<(AccountAddress, u64)>> {
        None
    }

    fn tip(height: u64) -> ExecutedTip {
        ExecutedTip {
            height,
            state_root_hash: Digest::hash(height.to_le_bytes()),
        }
    }

    #[test]
    fn should_evict_least_recently_read() {
        let mut cache = EvmNonceCache::new(2, EvmNonceCacheEvictionPolicy::LeastRecentlyRead);
        cache.reset_tip(tip(0));
        assert!(cache.insert_fetched(tip(0), [(address(1), 1), (address(2), 2)]));
        assert_eq!(cache.get(&address(1)), Some(1));
        assert!(cache.insert_fetched(tip(0), [(address(3), 3)]));
        assert_eq!(cache.len(), 2);
        assert_eq!(cache.get(&address(2)), None);
        assert_eq!(cache.get(&address(1)), Some(1));
        assert_eq!(cache.get(&address(3)), Some(3));
        assert_eq!(
            cache.missing(&[address(3), address(2), address(2)]),
            vec![address(2)]
        );
    }

    #[test]
    fn should_reject_nonces_read_at_superseded_tip() {
        let mut cache = EvmNonceCache::new(10, Default::default());
        assert!(!cache.insert_fetched(tip(0), [(address(1), 1)]));
        cache.reset_tip(tip(0));
        cache.apply_executed_block(tip(1), Some(vec![]));
        assert!(!cache.insert_fetched(tip(0), [(address(1), 1)]));
        assert_eq!(cache.len(), 0);
        assert!(cache.insert_fetched(tip(1), [(address(1), 1)]));
    }

    #[test]
    fn should_follow_executed_blocks() {
        let mut cache = EvmNonceCache::new(10, Default::default());
        cache.reset_tip(tip(0));
        assert!(cache.insert_fetched(tip(0), [(address(1), 1), (address(2), 2)]));

        cache.apply_executed_block(tip(1), Some(vec![(address(1), 5)]));
        assert_eq!(cache.tip(), Some(tip(1)));
        assert_eq!(cache.get(&address(1)), Some(5));
        assert_eq!(cache.get(&address(2)), Some(2));

        // An older block changes nothing.
        cache.apply_executed_block(tip(1), no_writes());
        assert_eq!(cache.get(&address(1)), Some(5));

        // Unknown writes, or a skipped block, clear the cache.
        cache.apply_executed_block(tip(2), no_writes());
        assert_eq!((cache.tip(), cache.len()), (Some(tip(2)), 0));
        assert!(cache.insert_fetched(tip(2), [(address(1), 5)]));
        cache.apply_executed_block(tip(4), Some(vec![]));
        assert_eq!((cache.tip(), cache.len()), (Some(tip(4)), 0));
    }

    #[test]
    fn should_deserialize_eviction_policy() {
        #[derive(Deserialize)]
        struct Wrapper {
            policy: EvmNonceCacheEvictionPolicy,
        }
        let wrapper: Wrapper = toml::from_str("policy = 'least_recently_read'").unwrap();
        assert_eq!(
            wrapper.policy,
            EvmNonceCacheEvictionPolicy::LeastRecentlyRead
        );
    }
}
