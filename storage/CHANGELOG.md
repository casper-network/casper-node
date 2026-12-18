# Changelog

All notable changes to this project will be documented in this file.  The format is based on [Keep a Changelog].

[comment]: <> (Added:      new features)
[comment]: <> (Changed:    changes in existing functionality)
[comment]: <> (Deprecated: soon-to-be removed features)
[comment]: <> (Removed:    now removed features)
[comment]: <> (Fixed:      any bug fixes)
[comment]: <> (Security:   in case of vulnerabilities)

## Unreleased 

### Changed 

* Disk-Based Block Store Caching. `LmdbBlockStore` (`storage/src/block_store/lmdb/lmdb_block_store.rs`) persists its `block_height_index`, `switch_block_era_id_index`, and `transaction_hash_index` lookups as dedicated LMDB tables -- `block_height_index_db`, `switch_block_era_id_index_db`, and `transaction_hash_index_db` -- directly on `LmdbBlockStore`, instead of rebuilding them as in-memory `BTreeMap`s
* `MAX_DB_COUNT` was raised from `17` to `20` to accommodate the three new named databases
## [5.0.1]

### Changed

- Update `casper-types` to 7.1.1 (node release 2.2.2) and subsequently to 8.0.0 (node release 2.2.4).
- Build block-store indexes in parallel during startup (node release 2.2.4).

### Fixed

- Correct validator bridge tracking and bridged unbond reward writeback (node release 2.2.2).
- Migrate reservation bids during validator key rotation and include cached changes in auction reservation prefix scans (node release 2.2.2).
- Follow validator bridges during evictions, queue bridged delegator reward overages against the current key, and reduce locked delegator stake before forced unbonding (node release 2.2.2).
- Allow system-initiated forced undelegation of purse delegators while retaining user-context URef checks (node release 2.2.4).
- Evict validators across the complete validator-key bridge chain (node release 2.2.4).

### Security

- Reject approval-hash collections whose lengths differ from their transaction lists before storage (node release 2.2.2).
- Reject validator key rotation to `PublicKey::System` and zero-amount bid withdrawals; exclude `PublicKey::System` from the sustain-share reward base (node release 2.2.2).
- Enforce approved spending limits for mint burns (node release 2.2.2).
- Restrict payment-purse access by execution phase and store refund-purse references with ADD-only rights (node release 2.2.2).
- Validate refund-purse selection (node release 2.2.4).

## 5.0.0

### Added

* Added system-level messaging: when a new contract version is installed or upgraded, four
  system messages are emitted on behalf of the system account advertising the package key,
  entity key, bytecode key, and version of the new deployment.
  **Note on system contracts:** The core system contracts (Mint, Auction, HandlePayment,
  StandardPayment) do not emit these system messages. They are not deployed via the standard
  WASM install/upgrade path and do not live in WASM space, so tracking them via the messaging
  system is intentionally out of scope.

* Added a field `rewards` handling to Config in the `runtime_native` module_

### Changed

* Modified the behavior of the protocol upgrade logic to add a sustain purse to the mints named keys if the rewards
  handling to sustain
* Modified the behavior of the protocol upgrade logic to recalculate the total supply at the point of protocol upgrade
* Modified the Genesis flow to support the rewards handling mode sustain in the Account/Contract model
* Modified the auction logic to keep track of a minimum delegation rate for validators

### Fixed

* Fixed a bug introduced during protocol version 2.0 in the genesis logic that did not include delegator stakes towards
  the total supply

## 4.0.1

### Changed
* Changed the withdraw bid behavior to return an UnbondingAmountTooLarge error instead of forcing a unbonding of the valdiator's bid 

### Fixed
* Fixed an issue in the storage create which allowed delegators to exceed the maximum limit set by the validator for the validator's bid

## 4.0.0

### Added
* Added `maximum_delegation_amount` field to the runtime native config struct.

### Fixed
* Fixed an issue regarding incorrect setting of delegator min max limits on validator bids

## 3.0.0

### Changed
* Update `casper-types` to v4.0.1, requiring a major version bump here.



## 2.0.0

### Added
* Add `ChunkWithProof` to support chunking of large values, and associated Merkle-proofs of these.



## 1.4.4

### Changed
* Update dependencies.



## 1.4.0

### Added
* Initial release of crate providing `Digest` type and hashing methods, including the structs to handle proofs for chunks of data.



[Keep a Changelog]: https://keepachangelog.com/en/1.0.0
[unreleased]: https://github.com/casper-network/casper-node/tree/dev
