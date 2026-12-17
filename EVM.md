# EVM Support Prototype

This document describes the current EVM support implemented in this
workspace, how signed Ethereum transactions move through Casper node
execution, and how to reproduce the working Foundry deployment flow.

The current scope is intentionally narrow. Casper node can accept and execute
`Transaction::Evm` transactions, store EVM execution results, and serve
read-only EVM calls through binary-port speculative execution consumed by sidecar. Native
Ethereum JSON-RPC remains a sidecar concern.

## EIP Glossary

Only EIPs referenced by this document or the current code are listed here.

| EIP | Link | Quick description |
| --- | --- | --- |
| [EIP-55][eip-55] | <https://eips.ethereum.org/EIPS/eip-55> | Mixed-case checksum encoding for Ethereum addresses. Casper has similar checksummed hex helpers. |
| [EIP-155][eip-155] | <https://eips.ethereum.org/EIPS/eip-155> | Replay protection for legacy transactions by including a chain ID in the signing payload. EVM transactions must carry the configured Casper EVM chain ID. |
| [EIP-2718][eip-2718] | <https://eips.ethereum.org/EIPS/eip-2718> | Typed transaction envelope format used by post-legacy Ethereum transaction types. The decoder accepts typed envelopes through Alloy. |
| [EIP-2930][eip-2930] | <https://eips.ethereum.org/EIPS/eip-2930> | Optional access-list transaction type. Access lists are preserved through decode and re-serialization, prepay 2,400 gas per address and 1,900 gas per storage key, and pre-warm those addresses and slots for the transaction. |
| [EIP-1559][eip-1559] | <https://eips.ethereum.org/EIPS/eip-1559> | Dynamic-fee transaction type with max fee and priority fee. Casper accepts this envelope when its effective priority fee is zero. |
| [EIP-1153][eip-1153] | <https://eips.ethereum.org/EIPS/eip-1153> | Cancun transient storage opcodes, `TLOAD` and `TSTORE`. |
| [EIP-4844][eip-4844] | <https://eips.ethereum.org/EIPS/eip-4844> | Blob transaction support. Rejected because blob sidecars, blob gas, and KZG data are not modeled. |
| [EIP-5656][eip-5656] | <https://eips.ethereum.org/EIPS/eip-5656> | Cancun `MCOPY` memory-copying opcode. |
| [EIP-6780][eip-6780] | <https://eips.ethereum.org/EIPS/eip-6780> | Cancun `SELFDESTRUCT` behavior, deleting only contracts created in the same transaction. |
| [EIP-7516][eip-7516] | <https://eips.ethereum.org/EIPS/eip-7516> | Cancun `BLOBBASEFEE` opcode. |
| [EIP-2537][eip-2537] | <https://eips.ethereum.org/EIPS/eip-2537> | Prague BLS12-381 precompiles at `0x0b` through `0x11`. |
| [EIP-2935][eip-2935] | <https://eips.ethereum.org/EIPS/eip-2935> | Prague block-hash history system contract. |
| [EIP-4788][eip-4788] | <https://eips.ethereum.org/EIPS/eip-4788> | Beacon roots system contract. This is a Cancun/Dencun EIP, but current Ethereum-compatible Osaka environments include it. |
| [EIP-6110][eip-6110] | <https://eips.ethereum.org/EIPS/eip-6110> | Prague execution-layer deposit requests derived from deposit contract logs. |
| [EIP-7002][eip-7002] | <https://eips.ethereum.org/EIPS/eip-7002> | Prague execution-layer triggerable withdrawal request contract. |
| [EIP-7251][eip-7251] | <https://eips.ethereum.org/EIPS/eip-7251> | Prague validator consolidation request contract and consensus changes. |
| [EIP-7549][eip-7549] | <https://eips.ethereum.org/EIPS/eip-7549> | Prague/Electra consensus-layer attestation change. |
| [EIP-7569][eip-7569] | <https://eips.ethereum.org/EIPS/eip-7569> | Dencun hardfork meta EIP. Osaka compatibility inherits its execution-layer surface. |
| [EIP-7600][eip-7600] | <https://eips.ethereum.org/EIPS/eip-7600> | Prague/Electra hardfork meta EIP. |
| [EIP-7623][eip-7623] | <https://eips.ethereum.org/EIPS/eip-7623> | Prague calldata floor cost. |
| [EIP-7642][eip-7642] | <https://eips.ethereum.org/EIPS/eip-7642> | `eth/69` networking cleanup. Not contract-visible for Casper EVM. |
| [EIP-7685][eip-7685] | <https://eips.ethereum.org/EIPS/eip-7685> | Prague execution-layer requests and `requests_hash` commitment. |
| [EIP-7691][eip-7691] | <https://eips.ethereum.org/EIPS/eip-7691> | Prague blob throughput increase. |
| [EIP-7702][eip-7702] | <https://eips.ethereum.org/EIPS/eip-7702> | Set-code transactions for EOAs. Type `0x04` transactions are accepted with non-empty authorization lists and access lists; Casper still rejects positive effective priority fees. |
| [EIP-7840][eip-7840] | <https://eips.ethereum.org/EIPS/eip-7840> | Blob schedule in execution-layer config files. |

## Current Status

Implemented in this workspace:

- `casper_types::evm` wrapper types for EVM addresses, hashes,
  transactions, accounts, config, and receipts.
- `Transaction::Evm` and `TransactionHash::Evm`.
- `ExecutionResult::Evm` carrying EVM receipt data.
- Global-state keys and values for EVM account identity links, nonce, code
  hash, bytecode, and storage.
- EVM hash wrappers backed by Casper `Digest` while preserving raw Ethereum
  32-byte values.
- `casper-executor-evm`, backed by `revm`, with Casper-owned public types.
- Contract runtime execution for finalized `Transaction::Evm` values.
- Casper fee and refund handling for EVM transactions.
- Binary-port `TrySpeculativeExec` for read-only `eth_call` support.
- Native Casper transfers to 20-byte EVM addresses when `[evm].enabled = true`,
  creating or funding the corresponding EVM-native purse identity.
- [EIP-7702][eip-7702] type `0x04` set-code transactions, with authorization
  lists passed through to `revm` for Osaka execution.
- [EIP-4788][eip-4788] beacon roots predeploy with a native direct-call
  handler that always reverts, at the installed bytecode's gas cost. Casper
  does not support beacon-root history or pre-block state updates.
- [EIP-2935][eip-2935] block-hash history predeploy and native direct-call
  lookup backed by indexed Casper block headers, at the installed bytecode's
  gas cost.
- [Canonical utility preinstalls](#preinstalls) at their standard addresses at
  genesis and protocol upgrade commit when EVM execution is enabled.

Implemented in the sidecar workspace for validation:

- Minimal Ethereum JSON-RPC methods on the existing `/rpc` endpoint:
  `eth_chainId`, `net_version`, `eth_blockNumber`, `eth_getBlockByNumber`,
  `eth_getBlockByHash`, `eth_getBalance`, `eth_getCode`,
  `eth_getTransactionCount`, `eth_sendRawTransaction`,
  `eth_getTransactionReceipt`, `eth_getLogs`, `eth_call`,
  `eth_estimateGas`, `eth_config`, `eth_gasPrice`, `eth_feeHistory`,
  `eth_maxPriorityFeePerGas`, `eth_newFilter`, `eth_getFilterChanges`,
  `eth_getFilterLogs`, `eth_uninstallFilter`, and `eth_subscribe`.
- `eth_getTransactionReceipt` projects logs stored in
  `ExecutionResult::Evm` as Ethereum receipt log entries.
- `eth_getBlockByNumber` projects `parentBeaconBlockRoot` as the parent Casper
  block hash. This sidecar projection is independent of the
  [EIP-4788][eip-4788] contract, which records no roots.
- Development-only Cargo patches pointing sidecar at this node workspace for
  unreleased `casper-types` and `casper-binary-port` changes.

Not implemented yet:

- Native Ethereum JSON-RPC in node.
- `eth_getStorageAt`, `eth_getTransactionByHash`, `eth_blobBaseFee`, and full
  transaction objects in block responses.
- [EIP-4844][eip-4844] blob transactions.
- Positive effective priority fees for [EIP-1559][eip-1559] and
  [EIP-7702][eip-7702] transactions.
- Access-list parameters for `eth_call`-style speculative execution.
- EVM log indexing optimized for historical queries.

### Inherited Prague and Cancun Compatibility Matrix

This matrix tracks inherited [EIP-7600][eip-7600] Prague/Pectra gaps and
[EIP-7569][eip-7569] as the inherited Dencun/Cancun execution-layer baseline.
Ethereum JSON-RPC method names below refer to the Ethereum
[Execution APIs][execution-apis] specification.

| Feature | Current status | Casper-specific gotchas / limitations |
| --- | --- | --- |
| `EvmSpec::Osaka` / `revm::SpecId::OSAKA` | Implemented. | Execution behavior is delegated to `revm`; Casper does not maintain its own EVM interpreter. |
| [EIP-2537][eip-2537] BLS12-381 precompiles | Delegated to `revm`. | Expected at `0x0b` through `0x11`, but Casper-owned conformance tests are still needed for gas costs, malformed input, subgroup checks, and failure behavior. |
| [EIP-2935][eip-2935] block-hash history contract | Implemented with Casper storage semantics. | The standard address, bytecode, and 8191-block interface are present, but direct calls read indexed LMDB block headers instead of Merkleized contract storage. There is no pre-block system call or gradual ring-buffer fill. |
| [EIP-4788][eip-4788] beacon roots contract | Intentionally unsupported (non-goal). | The standard address and bytecode are present, but direct `CALL` and `STATICCALL` lookups are intercepted and always revert, charging what the installed bytecode charges. Casper does not write beacon-root history. Do not treat this product decision as an open compatibility gap. |
| [EIP-6110][eip-6110] validator deposit requests | Missing / decision needed. | Ethereum-specific deposit-log-to-request flow. Full support requires [EIP-7685][eip-7685] request construction and commitment. |
| [EIP-7002][eip-7002] withdrawal request predeploy | Missing / decision needed. | Contract-visible predeploy at `0x00000961Ef480Eb55e80D19ad83579A64c007002` is absent. Full support requires queue/fee state, post-block extraction, and [EIP-7685][eip-7685] request output. |
| [EIP-7251][eip-7251] consolidation request predeploy | Missing / decision needed. | Contract-visible predeploy at `0x0000BBdDc7CE488642fb579F8B00f3a590007251` is absent. Full support has the same request-output dependency as EIP-7002. |
| [EIP-7549][eip-7549] consensus attestation change | Not applicable. | Consensus-layer attestation layout is not contract-visible for Casper EVM execution. |
| [EIP-7623][eip-7623] calldata floor cost | Partial. | `revm` Osaka should enforce checked execution semantics, but Casper needs acceptor/max-cost tests and pre-inclusion validation coverage for calldata-heavy transactions. |
| [EIP-7685][eip-7685] execution-layer requests | Missing / decision needed. | Casper block headers do not carry Ethereum `requests_hash`; needed if EIP-6110, EIP-7002, or EIP-7251 are implemented with Ethereum semantics. |
| [EIP-7691][eip-7691] blob throughput | Missing / blocked. | Blob throughput is moot while [EIP-4844][eip-4844] blob transactions are rejected. |
| [EIP-7702][eip-7702] set-code transactions | Partial. | Type `0x04` decode, authorization-list storage, and `revm` execution are implemented. Positive effective priority fees are rejected by Casper policy. |
| [EIP-7840][eip-7840] blob schedule config | Missing / blocked. | Requires blob support and Prague blob schedule configuration. |
| [EIP-7642][eip-7642] `eth/69` networking | Not applicable. | Ethereum devp2p execution-layer networking is outside Casper EVM smart-contract compatibility. |
| [EIP-1153][eip-1153] transient storage | Delegated to `revm`. | Expected to work under Osaka; add Casper-owned tests for `TLOAD`, `TSTORE`, revert behavior, and static-call restrictions. |
| [EIP-4844][eip-4844] blob transactions and blob fields | Missing. | Type `0x03` blob transactions are rejected. No blob sidecars, blob gas accounting, blob hashes, `blobGasUsed`, or `excessBlobGas` are modeled. |
| [EIP-5656][eip-5656] `MCOPY` | Delegated to `revm`. | Expected to work under Osaka; add explicit tests if Casper wants owned coverage. |
| [EIP-6780][eip-6780] `SELFDESTRUCT` behavior | Delegated to `revm`; covered by local Osaka tests. | Semantics are Osaka/Cancun EVM semantics, not a Casper-specific storage rule. |
| [EIP-7516][eip-7516] `BLOBBASEFEE` | Weak / incomplete. | Opcode may execute through `revm`, but Casper has no blob fee market, so the value is not Ethereum-meaningful. |

| Non-EIP execution surface | Current status | Casper-specific gotchas / limitations |
| --- | --- | --- |
| Standard precompiles `0x01` through `0x09` | Delegated to `revm`. | Casper has no local precompile table; compatibility depends on the selected `revm` mainnet provider. |
| [EIP-4844][eip-4844] KZG point-evaluation precompile `0x0a` | Delegated to `revm`, but incomplete as an environment. | The Osaka provider exposes this precompile; blob transactions and blob block fields remain out of scope. |
| EVM account model | Implemented. | Accounts are represented as split Casper global-state records for identity, nonce, code hash, bytecode, storage, and purse backing, not as one Ethereum account object. |
| EVM bytecode storage | Implemented. | Runtime bytecode is stored as `ByteCodeKind::EvmOsaka`; future bytecode-affecting forks should add new bytecode kinds. |
| EVM storage slots | Implemented. | Slots are Casper `U256` values under `Key::Evm(EvmAddr::Storage(..))`; zero writes prune state. |
| Logs and receipts | Implemented. | Node stores EVM receipts/logs; sidecar computes Ethereum-style blooms and receipt roots from stored EVM receipts. Blob receipts are absent. |
| `BLOCKHASH` opcode | Implemented with Casper semantics. | The most recent 256 indexed Casper block hashes are read by height from LMDB. This remains separate from the 8191-block [EIP-2935][eip-2935] interface. |
| `NUMBER`, `TIMESTAMP`, `GASLIMIT`, `BASEFEE` | Implemented. | Timestamp is Casper block time in seconds. Base fee is chainspec-configured and wei-denominated through `wei_per_mote`, not Ethereum's dynamic base-fee adjustment. |
| `COINBASE` | Implemented with Casper semantics. | The address is derived from the Casper block proposer public key. |
| `CHAINID` | Implemented. | Transaction chain ID is enforced against chainspec `[evm].chain_id`. |
| `PREVRANDAO` | Implemented with Casper semantics. | The value is derived from the parent Casper block's accumulated seed. It provides Casper randomness, not Ethereum beacon-chain RANDAO semantics. |
| `BLOBHASH` and blob-related block context | Missing / misleading. | No accepted blob transactions means no meaningful blob versioned hashes, blob gas, or blob fee context. |
| Fee charging | Casper-specific. | `revm` fee charging is disabled; Casper hold, refund, and fee accounting owns balance effects according to the chainspec. |

| Transaction / admission surface | Current status | Casper-specific gotchas / limitations |
| --- | --- | --- |
| Legacy transactions | Implemented. | Casper requires a chain ID; unprotected legacy transactions are rejected. Signed gas price must equal the configured EVM base fee. |
| [EIP-2930][eip-2930] access-list transactions | Implemented. | Access-list entries are stored with the transaction, charged through `revm`'s intrinsic-gas accounting, and pre-warmed for EIP-2929 warm/cold access costs. |
| [EIP-1559][eip-1559] dynamic-fee transactions | Partial. | Accepted when the effective priority fee is zero; a non-zero cap is allowed when the max fee leaves no tip headroom. |
| [EIP-7702][eip-7702] set-code transactions | Partial. | Authorization-list and access-list behavior is implemented; positive effective priority fees are rejected. |
| [EIP-4844][eip-4844] blob transactions | Missing. | Type `0x03` transactions are rejected before execution. |
| Non-empty access lists | Implemented. | Supported across EIP-2930, EIP-1559, and EIP-7702. Intrinsic gas includes 2,400 gas per access-list address and 1,900 gas per storage key; admission rejects transactions whose gas limit cannot cover the intrinsic gas. |
| Positive effective priority fees | Casper policy limitation. | Rejecting effective tips avoids charging users for a priority signal the node does not honor, but it differs from Ethereum admission policy. |

| Sidecar / JSON-RPC surface | Current status | Casper-specific gotchas / limitations |
| --- | --- | --- |
| [`eth_getBlockByNumber`][execution-apis], [`eth_getBlockByHash`][execution-apis] | Partial. | Project `parentBeaconBlockRoot` as the parent Casper block hash. `fullTransactions=true` is unsupported, several fields are placeholders or Casper-derived, and blob fields are absent. |
| [`eth_call`][execution-apis] | Partial. | Uses binary-port speculative execution. Numeric historical block heights are supported; pending state, state overrides, block overrides, access lists, and EIP-1559 fee fields are missing. |
| [`eth_getTransactionReceipt`][execution-apis] | Implemented / partial. | Projects stored EVM receipts for transaction types `0`, `1`, `2`, and `4`; no blob transaction receipts. |
| [`eth_getLogs`][execution-apis], [`eth_newFilter`][execution-apis], [`eth_getFilterChanges`][execution-apis], [`eth_getFilterLogs`][execution-apis], [`eth_uninstallFilter`][execution-apis], [`eth_subscribe`][geth-pubsub] | Implemented / partial. | Filters are process-local and range-limited; log scans are not optimized for large historical ranges; `removed` is always `false`. |
| [`eth_getTransactionCount`][execution-apis] | Partial. | Reads latest EVM nonce; block selectors are not historical. |
| [`eth_getBalance`][execution-apis], [`eth_getCode`][execution-apis] | Implemented in sidecar. | Standard tags and numeric block heights are supported. |
| [`eth_getStorageAt`][execution-apis] | Missing. | Required for general contract storage inspection. |
| [`eth_estimateGas`][execution-apis] | Implemented in sidecar. | Searches for the smallest successful gas limit within 1.5%, as geth does, starting from the simulated gas use plus the gas refund that speculative execution reports. |
| [`eth_gasPrice`][execution-apis], [`eth_feeHistory`][execution-apis], [`eth_maxPriorityFeePerGas`][execution-apis] | Implemented in sidecar. | Reports the fixed base fee and zero priority rewards; [`eth_blobBaseFee`][execution-apis] remains blocked on blob support. |
| [`eth_getTransactionByHash`][execution-apis] | Missing. | Expected by ordinary Ethereum tooling. |

## Osaka Compatibility

[EIP-7607][eip-7607] defines Osaka/Fusaka. Osaka is Casper's first EVM baseline;
Prague was never released, so there is no Prague compatibility mode or state
migration. Binary `EvmSpec` tag `0` and bytecode-kind tag `3` now identify Osaka.
Prague/Pectra and Cancun/Dencun execution behavior is inherited. Casper's EVM mode is not an Ethereum consensus client,
so the compatibility target is the EVM execution behavior, precompiles,
predeploys, transaction envelopes, observable block context, and JSON-RPC
projection that Ethereum smart contracts and tooling expect.

`EvmSpec::Osaka` maps to `revm::SpecId::OSAKA`. That activates Osaka
interpreter, gas, transaction, and precompile behavior inside `revm`. Casper
still has to provide the system-contract state, block hooks, block/request
metadata, transaction admission rules, and sidecar projection around that
executor.

[EIP-4788][eip-4788] is not an Osaka core EIP; it was introduced in the
previous Cancun/Dencun upgrade. It is included in this review because an Osaka
Ethereum-compatible environment has this contract. In this branch, Casper
installs the exact EIP-4788 runtime bytecode at
`0x000F3df6D732807Ef1319fB7B8bB8522d0Beac02`. Direct `CALL` and `STATICCALL`
lookups are intercepted by the Casper precompile provider and always revert.
That is EIP-4788's answer for a timestamp with no stored root, and the answer
the installed bytecode gives when run against Casper state, for example through
`DELEGATECALL`.

Casper does not support Ethereum beacon-chain roots, run the EIP-4788 pre-block
system call, or persist its ring buffer, so no timestamp has a root. This is an
intentional product non-goal, not an open gap; revisit it only if the product
decision changes. The detailed, audited compatibility matrix is in
[Current Status](#current-status).

Casper installs the exact EIP-2935 runtime bytecode at
`0x0000F90827F1C53a10cb7A02335B175320002935`. Direct `CALL` and `STATICCALL`
lookups are intercepted natively and read indexed Casper block headers through
the data access layer. Casper does not execute an EIP-2935 block-boundary
system call or populate the standard contract-storage ring.

#### Gas for native system-contract calls

`DELEGATECALL` and `CALLCODE` into either predeploy run the installed bytecode;
only direct `CALL` and `STATICCALL` are served natively. A native call is
charged what the installed EIP bytecode charges for the same outcome, before
any block-store read. This follows the
[Gas costs section of EIP-2935][eip-2935-gas-costs]: calls to the history
contract follow normal EVM execution semantics, and the first call pays to warm
the account and storage slots it accesses. EIP-4788 states no gas rules for
reads, so its calls are charged the same way:

| Request | EIP-2935 | EIP-4788 |
| --- | ---: | ---: |
| Input is not one 32-byte word | 47, revert | 46, revert |
| Height at or after the current block, or timestamp zero | 79, revert | 72, revert |
| Height older than 8,191 blocks | 106, revert | — |
| Height in the window, or any other timestamp | 125 + `SLOAD`, block hash or zero | 104 + `SLOAD`, revert |

The `SLOAD` is the bytecode's one read of the predeploy's ring slot,
`height % 8191` or `timestamp % 8191`, priced as [EIP-2929][eip-2929] prices
any `SLOAD`: 2,100 gas when cold, or 100 when the transaction has already
accessed the slot, through an earlier call or its access list. The native call
loads the slot through `revm`'s journal, so warmth follows the same rules as for
the bytecode: a successful EIP-2935 lookup leaves its slot warm for the rest of
the transaction, and a reverting call undoes that. A first lookup of a height
therefore costs 2,225 and a repeat 225. Every EIP-4788 call reverts, so it costs
2,204 unless its slot is in the transaction's access list (204).

The load exists to record the warm access; the value read is ignored, and the
answer still comes from the block store. `revm`'s journal cannot warm a slot
without loading it, so a call whose slot is cold reads it from Global State as a
cold `SLOAD` does, and the cold surcharge pays for that read. The
slot is always empty: no Casper code path writes the predeploys' storage, since
direct calls are served natively and `DELEGATECALL` and `CALLCODE` run the
bytecode against the caller's storage. A warm slot is served from the journal
without a read.

Charging follows `revm`'s `SLOAD`: the warm price is charged before the slot is
loaded, and the 2,000-gas cold surcharge after it, if the slot was cold. A call
that cannot cover the warm price reads nothing; one that cannot cover the cold
surcharge does not load a cold slot; neither reads the block store. Either halts
with `OutOfGas(Precompile)` and consumes its gas, as `revm`'s precompiles do.
The non-`SLOAD` costs are fixed sums of Osaka opcode prices along each path
through the bytecode, broken down per path in `types/src/chainspec/evm.rs`.
Nothing computes them from the bytecode at runtime, so a fork that reprices any
of those opcodes needs its own schedule. The active `[evm].spec` selects it
(`EvmSpec::system_contract_costs`), and `revm`'s gas parameters for that spec
price the `SLOAD`. Executor tests run the installed bytecode through
`DELEGATECALL` and assert that it charges what the native call charges, so a
schedule that no longer matches fails them. These values are not yet derived
from benchmarks on minimum validator hardware.

The highest-priority smart-contract-visible gaps are request predeploy
decisions for [EIP-7002][eip-7002] and
[EIP-7251][eip-7251], and explicit inherited Prague conformance coverage for
[EIP-2537][eip-2537], [EIP-7623][eip-7623], and [EIP-7702][eip-7702].

### Osaka execution and admission

Contract fixtures compile with `solc --evm-version osaka`; a compiler supporting
that target is required (Solidity 0.8.31 or newer).

Pinned `revm` 43.0.3 implements the five Osaka execution/admission changes:

| EIP | Behavior |
| --- | --- |
| [EIP-7823][eip-7823] | MODEXP rejects any declared base, exponent, or modulus length above 1,024 bytes. Failure consumes forwarded call gas and returns a failed call to its caller. |
| [EIP-7825][eip-7825] | Individual signed transactions have a gas cap of 16,777,216, enforced before the configured block gas limit in admission, packing/received-block footprints, and signed speculation; checked execution also enforces it. |
| [EIP-7883][eip-7883] | MODEXP uses Osaka repricing, including the 500-gas minimum. |
| [EIP-7939][eip-7939] | `CLZ` counts leading zero bits at 5 gas. |
| [EIP-7951][eip-7951] | `P256VERIFY` at `0x100` is warm and costs 6,900 gas. |

Unsigned read-only `eth_call` simulations bypass the transaction cap while
retaining Osaka interpreter and precompile rules. Omitted call gas uses the
configured block limit; explicit gas above that limit is rejected. Estimates
search below `min(block limit, 16,777,216, largest EVM lane limit, supplied gas
when present)`, clamping oversized input, for the smallest gas limit with which
the call succeeds. EVM speculative execution results report the gas refund next
to the receipt, because the call needs its gas used plus that refund while it
runs. Casper block
gas limits and fee policies are unchanged. Blob changes, Ethereum RLP block
limits, consensus, and networking are outside this compatibility scope.

### Adapted EIP-7910 configuration API

The node's binary port supplies source documents for the sidecar's adapted
`eth_config` API. The existing `ChainspecRawBytes` request returns the running
documents loaded at startup. `FutureChainspec { protocol_version }` returns the
complete source documents for one installed future protocol version, using
the existing `ChainspecRawBytes` response type: `chainspec.toml` plus optional
`accounts.toml` and `global_state.toml` bytes. A version that is not currently
staged returns an empty response.

`StagedProtocolVersions` takes no arguments and returns a sorted
`Vec<ProtocolVersion>` containing all currently staged versions, including an
empty vector when none are staged. The list comes from the same cached scan
as `FutureChainspec`; discovery failures return `InternalError`. This lightweight
snapshot allows sidecar to recover the staged-version set after a restart or
reconnect without depending on SSE replay. Consumers can subscribe to SSE,
buffer staging events, fetch the snapshot and required documents, and then
process buffered events while deduplicating versions.

The upgrade watcher publishes `StagedProtocol(protocol_version)` over SSE
when it detects a newly staged version, including versions installed before
node startup. Unchanged scans, edits, and removals do not emit staging events;
removing and later staging a version again emits a new event. Notifications
contain only the protocol version and are published after its documents are
cached, allowing consumers to fetch and cache individual versions instead of
polling complete documents. Integrating these events and per-version requests
into the sidecar is separate downstream work.

The upgrade watcher refreshes future documents on its normal scan interval,
including edits that keep version and activation unchanged. Whole documents
retain comments and unknown future settings. The node checks readability,
directory/version agreement, and network identity. Discovery failures return a
binary `InternalError` response, with the detailed diagnostic logged by the node.
An envelope exceeding the configured binary message limit returns `ResponseTooLarge`.
Status and upgrade selection remain independent of discovery failures.
Consumers select the nearest and furthest versions, validate future EVM
configurations, and assemble the Ethereum fields and contract maps.

`current` describes the running chainspec, `next` the nearest installed future
protocol version, and `last` the furthest. Both future fields are null when
absent and identical for a single future version. Each snapshot exposes a hex
`chainId`, named hex address maps `precompiles` and `systemContracts`, and a
`casper` object with `protocolVersion`, native `activationPoint`, and complete
`evmConfig`. Per [EIP-7910][eip-7910], these are configuration snapshots, not
predictions of activation order or finalized state.

Casper uses era activations, so `activationTime` is null for era-based
activation and zero for genesis. `forkId` and `blobSchedule` are null. Disabled
EVM snapshots expose empty active-contract maps. The sidecar uses shared Casper
registries, tested against the selected executor provider and the installation
registry, to advertise the actual precompile set (`0x01`–`0x11`, including KZG,
plus `P256VERIFY` at `0x100`). System-contract maps expose only
`BEACON_ROOTS_ADDRESS` and `HISTORY_STORAGE_ADDRESS`; the reverting
beacon-root behavior described above is preserved. Canonical utility
preinstalls are separate from the system-contract map.

## Preinstalls

Preinstalls are utility contracts whose runtime bytecode is installed directly
at their canonical EVM addresses. When `[evm].enabled = true`, the node upserts
them at genesis and during protocol upgrade commit, immediately after the EVM
predeploys. No deployment transaction is required.

Installation is idempotent: matching code is retained, missing code records are
restored, and conflicting code is rejected. Existing account metadata,
balances, nonces, and storage are preserved. The chainspec supplies a list of
installation address and runtime Keccak-256 checksum pairs; runtime bytes are
separate protocol assets:

```toml
[evm]
preinstalls = [
    # Multicall3; the second value is a 32-byte runtime checksum.
    ["0xcA11bde05977b3631167028862bE2a173976CA11", "0xd5c15df687b16f2ff992fc8d767b4216323184a2bbc6ee2f9c398c318e770891"],
]
```

The list is required; an empty list installs no utility contracts. The node has no
compiled preinstall registry. Addresses must contain exactly 20 bytes and
checksums exactly 32 bytes; when EVM is enabled, duplicate addresses, including
differences in hex case, are rejected during chainspec validation and upgrade
discovery. The list is serialized in the configured order and included in the
chainspec hash. All validators must receive the same finalized list and assets
before activation. Only runtime code is installed; constructors are not executed.
Removing an entry in a later chainspec does not delete existing on-chain code.

The selected protocol directory is the directory containing `config.toml` and
`chainspec.toml`. Runtime lookup is always `preinstalls/<hash>.bin` in that
directory, using lowercase hash digits without `0x`. Each file contains raw
runtime bytes, not hexadecimal text or creation bytecode. There is no additional
node config setting, network download, or search through other protocol versions.

When EVM is enabled, node startup validates every listed file. The upgrade
watcher validates the nearest staged package's assets when that version enables
EVM; missing, unreadable, empty or mismatched files are reported and withhold
that upgrade. The current node continues running and retries validation on
subsequent scans.
Genesis and upgrade commit reread and verify the files when EVM is enabled;
upgrade loading is covered by the existing commit timeout. The storage installer
also verifies separately supplied bytecode against the configured checksums.
With EVM disabled, preinstall key validation and file loading are skipped.

`ChainspecRawBytes` contains the manifest and its existing companion files, not
these runtimes. A recipient needs the matching protocol assets to perform
activation. Protocol config archives and external launcher/staging tooling must
copy the complete `preinstalls/` directory beside the selected chainspec. The
canonical repository assets live in `resources/evm/preinstalls`; local chainspec
generation copies them into `resources/local/preinstalls`.

For the initial EVM rollout, the protocol upgrade that first enables EVM
should contain a non-empty `[evm].preinstalls` list with the expected contracts
below. EntryPoint and SenderCreator must be included together. This is a
rollout requirement: the generic installer accepts an empty list and does
not populate the expected list automatically.

The [local chainspec template](resources/local/chainspec.toml.in) configures no
utility preinstalls. The [EVM devnet chainspec](resources/evm/chainspec.toml)
and [integration tests](executor/evm/tests/preinstalls.rs) use the initial
rollout list below, each contract under its upstream license:

| Preinstall | License | Canonical address | Ethereum mainnet reference |
| --- | --- | --- | --- |
| Multicall3 | MIT | `0xcA11bde05977b3631167028862bE2a173976CA11` | [Etherscan: Read Contract](https://etherscan.io/address/0xcA11bde05977b3631167028862bE2a173976CA11#readContract) |
| Arachnid CREATE2 deployer | Unlicense | `0x4e59b44847b379578588920cA78FbF26c0B4956C` | [Etherscan: Code](https://etherscan.io/address/0x4e59b44847b379578588920cA78FbF26c0B4956C#code) |
| Safe Singleton Factory | MIT | `0x914d7Fec6aaC8cd542e72Bca78B30650d45643d7` | [Etherscan: Code](https://etherscan.io/address/0x914d7Fec6aaC8cd542e72Bca78B30650d45643d7#code) |
| ERC-2470 Singleton Factory | CC0-1.0 | `0xce0042B868300000d44A59004Da54A005ffdcf9f` | [Etherscan: Code](https://etherscan.io/address/0xce0042B868300000d44A59004Da54A005ffdcf9f#code) |
| Permit2 | MIT | `0x000000000022D473030F116dDEE9F6B43aC78BA3` | [Etherscan: Read Contract](https://etherscan.io/address/0x000000000022D473030F116dDEE9F6B43aC78BA3#readContract) |
| SenderCreator v0.8 | GPL-3.0 | `0x449ED7C3e6Fee6a97311d4b55475DF59C44AdD33` | [Etherscan: Read Contract](https://etherscan.io/address/0x449ED7C3e6Fee6a97311d4b55475DF59C44AdD33#readContract) |
| EntryPoint v0.8 | GPL-3.0; OpenZeppelin dependencies: MIT | `0x4337084D9E255Ff0702461CF8895CE9E3b5Ff108` | [Etherscan: Read Contract](https://etherscan.io/address/0x4337084D9E255Ff0702461CF8895CE9E3b5Ff108#readContract) |

The Etherscan references open the same addresses on Ethereum mainnet for
comparing bytecode, interfaces, and read results. Multicall3 aggregates
contract calls in one EVM execution and exposes block and chain information.
Getters such as `getChainId()`, `getBlockNumber()`, and `getBasefee()` return
values for the network on which they execute.

The Arachnid deployer is Foundry's default CREATE2 factory. Calls contain a
32-byte salt followed by creation bytecode, and return the created address as
20 bytes. This permits deterministic deployments using ordinary transactions
at the configured gas price, without the factory's presigned bootstrap
transaction. See the [upstream usage guide](https://github.com/Arachnid/deterministic-deployment-proxy).

Safe Singleton Factory exposes the same raw salt/creation-code interface at
the address used by Safe's deployment tooling. Preinstalling the factory
provides deterministic deployment infrastructure; Safe wallet implementations
and proxy factories are deployed separately. See the [Safe factory guide](https://github.com/safe-fndn/safe-singleton-factory).

The [ERC-2470 Singleton Factory](https://eips.ethereum.org/EIPS/eip-2470)
provides the ABI method `deploy(bytes initCode, bytes32 salt)`. It deploys via
CREATE2 with zero value and returns an ABI-encoded address, or the zero
address on failure. Its calldata and failure behavior differ from the two
raw factories above.

[Permit2](https://docs.uniswap.org/contracts/permit2/overview) provides shared
ERC-20 allowance management and signature-based transfers. Tokens still need
to authorize Permit2 through their own `approve` method. Its EIP-712 domain
uses the executing network's chain ID and canonical Permit2 address; the
mainnet runtime's cached domain is recomputed on other chain IDs. Allowances
and signature nonces begin empty and are preserved through protocol upgrades.

[EntryPoint v0.8](https://github.com/eth-infinitism/account-abstraction/tree/4cbc06072cdc19fd60f285c5997f4f7f57a588de)
processes ERC-4337 UserOperations. It and SenderCreator must be installed
together: their mainnet runtimes already contain the immutable addresses that
link the pair, and SenderCreator authorizes only that EntryPoint. The installed
EntryPoint recomputes its EIP-712 domain on other chain IDs and uses the
Osaka-supported transient reentrancy guard. Deposits, stakes, and nonce
mappings begin empty and are preserved through upgrades.

Bundlers, account factories, and wallet integrations require configuration for
the network, and bundled transactions pay the configured fees.

Preinstallation leaves the base fee and transaction admission rules unchanged.
Runtime bytecode and attribution are retained in
[`resources/evm/preinstalls`](resources/evm/preinstalls/README.md). The README
records pinned sources, addresses, runtime hashes, lengths, and constructor
immutables; complete upstream license notices accompany the binaries.

Distributors must preserve the notices and provide the exact corresponding
source for GPL runtimes while distributing them. Later network releases can
extend the table with additional canonical tools; existing matching contracts
are retained by the idempotent upsert.

## Transaction Shape

`Transaction::Evm` stores `casper_types::evm::Transaction` directly, like the
other top-level transaction variants. It is not boxed, and it is not stored as
a raw signed RLP blob. The EVM transaction is stored as:

- Casper envelope metadata: `timestamp` and `ttl`.
- Decoded unsigned Ethereum payload fields:
  `kind`, `chain_id`, `nonce`, gas fields, `value`, `input`, and `to`.
- [EIP-7702][eip-7702] authorization-list items when `kind` is `Eip7702`.
- Claimed/recovered EVM sender address: `from`.
- Ethereum signed transaction hash: `hash`.
- Exactly one Casper `Approval` containing the Ethereum secp256k1 signature.

The generic transaction initiator is not stored as another EVM transaction
field. `EvmTransaction::initiator_addr()` derives
`InitiatorAddr::Eoa(transaction.from())` on demand. This keeps the 20-byte EVM
identity intact and avoids requiring callers such as sidecar's `eth_call` path
to fabricate a Casper `AccountHash` for an Ethereum address.

`evm::Hash`, `evm::Topic`, and `evm::TransactionHash` are `Digest`-backed
wrappers, but their constructors preserve the supplied 32 bytes as raw
Ethereum values. They do not hash the bytes again. `evm::Hash` is used for
EVM bytecode hashes and other hash-shaped EVM values. `evm::Topic` is used for
EVM log topics. EVM storage slots and storage values use Casper `U256`, matching
revm's `StorageKey = U256` and `StorageValue = U256` boundary. `evm::TransactionHash`
is the Ethereum transaction hash produced from the signed Ethereum envelope.

The Ethereum transaction hash remains Ethereum-compatible. For an EVM
transaction:

```text
Transaction::hash() == TransactionHash::Evm(evm_transaction.hash())
```

The EVM hash is the Ethereum signed transaction hash, not a Casper hash of the
serialized `Transaction::Evm` wrapper.

## RLP To Approval Conversion

The raw signed Ethereum RLP transaction is handled outside node by sidecar.
The current `eth_sendRawTransaction` flow is:

1. Sidecar receives raw signed Ethereum RLP.
2. Sidecar calls:

   ```rust
   evm::Transaction::from_signed_rlp(raw, Timestamp::now(), ttl)
   ```

3. `from_signed_rlp` decodes the Ethereum envelope.
4. It rejects unsupported transaction forms:
   - [EIP-4844][eip-4844] blob transactions.
   - Unknown typed transactions.
5. It preserves EIP-2930 access-list entries on the transaction.
6. For [EIP-7702][eip-7702] type `0x04`, it requires a non-empty
   authorization list and a call target, then stores authorization tuples as
   EVM transaction data.
7. It extracts the unsigned Ethereum payload fields.
8. It recovers the secp256k1 public key and EVM address.
9. It converts the Ethereum signature into one `EvmApproval`:
   - `Approval.signer` is the recovered secp256k1 public key.
   - `Approval.signature` is the 64-byte secp256k1 `(r, s)` signature.
   - `EvmApproval.y_parity` is the Ethereum recovery parity carried by the
     signed payload as legacy `v` or typed-transaction `yParity`.
10. It stores the Ethereum signed transaction hash.
11. Sidecar wraps the value as `Transaction::Evm` and submits it to node over
   the existing binary-port transaction submission path.

Node does not receive the raw RLP blob for `eth_sendRawTransaction`. Node
receives a typed `Transaction::Evm` whose EVM approval contains the Ethereum
signature and recovery parity.

## Approval Handling

`Transaction::Evm` stores one `EvmApproval`, a wrapper around the normal Casper
`Approval` plus Ethereum `y_parity`. The wrapper is needed because
`Signature::Secp256k1` is only the canonical 64-byte ECDSA signature, `r || s`;
it does not contain Ethereum's recovery parity. Without storing that parity,
the node has to infer it by trying recovery IDs when reconstructing the signed
Ethereum envelope.

For transaction identity and block approval accounting, `Transaction::Evm`
still exposes the wrapped Casper approval through the same approval mechanics
as other transaction variants:

- `Transaction::approvals()` returns the EVM approval set.
- `Transaction::compute_approvals_hash()` computes the hash of that approval
  set.
- `Transaction::compute_id()` combines `TransactionHash::Evm` with the EVM
  approvals hash.
- Finalized approvals checksums include EVM approvals through the same storage
  mechanism used by other transactions.
- Block execution computes approvals checksums across EVM and non-EVM
  transactions.

The cryptographic verification is EVM-specific. Deploy and V1 transaction
approvals verify Casper signatures over Casper transaction hashes.
`Transaction::Evm::verify()` reconstructs the signed Ethereum envelope using
the stored payload and approval, then checks:

- There is exactly one EVM approval.
- The approval uses secp256k1.
- The stored `y_parity` and `(r, s)` signature recover the approval signer.
- The recovered EVM address matches the stored `from`.
- The reconstructed Ethereum signed transaction hash matches the stored EVM
  hash.

This avoids double signing. The Ethereum signature becomes the single Casper
approval inside the `Transaction::Evm` approval wrapper.

The generic `Transaction::sign` API also has an EVM implementation. For
`Transaction::Evm`, it requires a secp256k1 secret key, signs the Ethereum
signing hash using recoverable prehash semantics, replaces the approval set
with exactly one Ethereum-style approval, recomputes `from`, and recomputes the
Ethereum signed transaction hash. `evm::Transaction::try_sign` returns an
error for non-secp256k1 keys; the infallible top-level `Transaction::sign`
path panics with a clear message, matching the existing infallible signing API
style.

Approvals for EVM transactions are part of the Ethereum transaction identity.
Changing the approval changes the reconstructed signed Ethereum envelope and
therefore the Ethereum transaction hash. For that reason finalized approval
handling treats the EVM approval as immutable transaction content. The
top-level approval replacement hook used after storage lookup leaves
`Transaction::Evm` unchanged.

## Acceptor Validation

`Transaction::Evm` is converted into `MetaTransaction::Evm` and routed through
the normal transaction acceptor skeleton. EVM branches only where the payload
genuinely differs from Deploy and native Transaction::V1 payloads: identity, balance
lookup, no Casper session/payment validation, and EVM-specific chainspec
checks.

For client-submitted EVM transactions, the acceptor currently validates:

1. `[evm].enabled` must be true.
2. `evm_transaction.verify()` must pass.
3. The transaction must not be expired.
4. `evm_transaction.chain_id()` must be present.
5. The EVM chain ID must equal `[evm].chain_id`.
6. The EVM gas limit must not exceed `[evm].block_gas_limit`.
7. A transaction with a non-empty EIP-2930 access list must have a gas limit
   that covers its intrinsic gas, including access-list prepayments.
8. Signed legacy and [EIP-2930][eip-2930] gas price must equal
   `[evm].base_fee * [evm].wei_per_mote`.
9. [EIP-1559][eip-1559] `max_fee_per_gas` must be at least
    `[evm].base_fee * [evm].wei_per_mote`.
10. [EIP-1559][eip-1559] `max_priority_fee_per_gas` must not exceed
    `max_fee_per_gas`, and the resulting effective priority fee must be zero.
    A non-zero cap is valid when `max_fee_per_gas` equals the base fee.
11. The transaction value must be exactly convertible from wei to motes using
    `[evm].wei_per_mote`. This conversion is used for ingress validation and
    required-balance accounting only; values containing a fractional mote are
    rejected rather than rounded.
12. The EVM account identity for `from` must resolve to a balance, or the
    recovered secp256k1 signer must resolve to a Casper account balance or the
    address's deterministic EVM purse balance.
13. The transaction nonce must be at least the EVM nonce in global state
    (defaulting to `0` before the first EVM transaction for that address) and
    at most `[evm].max_nonce_gap` ahead of it. A lower nonce is rejected with
    `InvalidNonce`; a higher one with `NonceTooFarAhead`.
14. That balance must meet the chain baseline motes requirement.

The acceptor does not require a Casper `AddressableEntity` for every EVM
address. The EVM sender identity is `transaction.from()`. If the EVM address is
linked to `Key::Account(account_hash)`, the Casper account's main purse is used.
If it is an EVM-native identity, the stored purse is used. If no EVM identity
exists yet, the acceptor uses the recovered signer public key to check the
corresponding Casper account balance, falling back to the address's
deterministic EVM purse when no Casper account exists. The runtime later checks
the full EVM maximum fee amount.

The nonce check is also applied to peer-sourced EVM transactions before storage,
so a gossiped transaction with a stale nonce, or one too far ahead, is rejected
before it can enter the transaction buffer.

## Multiple Transactions Per Sender

A sender may have several EVM transactions in flight, and one block may carry
several of them, as long as they execute in nonce order.

- **Admission.** The acceptor checks the nonce against the latest executed state
  only, allowing nonces up to `[evm].max_nonce_gap` ahead. It cannot see the
  sender's other pending transactions, so gaps and duplicate nonces are
  admitted.
- **Gossip.** A client's EVM transactions are held for a short window (500 ms,
  opened by the sender's first transaction), or until
  `[evm_transaction_batcher] max_batch_size` of them (node config, default 10,
  2 to 100) are waiting. Then they are sorted by nonce, then by hash, and
  gossiped as one batch; a lone transaction is gossiped as usual. The batcher
  does not correct the sender's input: nonce gaps and transactions sharing a
  nonce stay in the batch and fail on execution as they would otherwise. Only
  the batch's ordered transaction IDs are gossiped. A peer missing any of them
  fetches the transactions one at a time, in batch order, with the
  `BatchedTransaction` fetch request, and holds them in memory: nothing is
  stored until the whole batch has arrived. A batch therefore never has to fit
  into one network message. Peers reject batch IDs listing more than 100
  transactions, ignore batches larger than their own `max_batch_size`, and drop
  a batch as soon as a fetched transaction is from another sender, is out of
  batch order, or fails the acceptor's chainspec checks (it must fit an EVM
  lane and have the right chain ID and acceptable fees), so no transaction
  larger than an EVM lane allows is held. A batch is also dropped if its
  transactions are not all fetched within one fetcher peer timeout per
  transaction of `max_batch_size`. A node fetches at most
  `[evm_transaction_batcher] max_in_flight_batch_fetches` batches at a time
  (node config, default 10, 0 for unlimited) and ignores batches announced
  beyond that. A complete batch is passed to the acceptor in batch order. If
  all of it is accepted it is gossiped onwards as a batch, otherwise the
  accepted transactions are gossiped on their own. It enters the transaction
  buffer as a unit.
- **Proposal.** Only one EVM lane may be defined, so a sender's transactions
  execute in the order the proposer places them. The proposer groups EVM
  transactions by sender and takes each sender's run lowest nonce first (ties
  broken by hash), interleaving senders round-robin. Nonces are not validated:
  gaps and repeated nonces are proposed as they are. A run stops at a
  transaction that cannot be added to the block; the rest of it is proposed
  again later. Transactions held by an earlier, not yet executed proposal are
  skipped, on the assumption that proposal is finalized first.
- **Execution.** Transactions execute in block order. Ordering is not a block
  validity rule, so a proposer that ignores it produces a valid block. Any EVM
  transaction whose nonce is not the sender's next nonce at that point fails
  with a halt receipt, zero gas and zero cost, without touching state. The
  reason is logged at `info`.

Limitations: only transactions submitted to the same node within one window are
batched. A run spread over several nodes, sent out of nonce order, or sent
further apart than the window may reach proposers piecemeal. Its later
transactions can then be proposed before the earlier ones and fail. The
proposer cannot read the sender's current nonce, so a run whose first nonce is
not the sender's next nonce fails entirely.

## Runtime Execution

Finalized block execution now routes EVM transactions through the same
per-transaction accounting skeleton used by Deploy and native Transaction::V1 payloads.
Runtime constructs `MetaTransaction::Evm` before entering the loop's normal
balance, hold, refund, fee, and artifact builder flow.

At the start of each loop iteration runtime checks whether the stored
transaction is EVM:

```text
evm_transaction = stored_transaction.as_evm()
meta_transaction = MetaTransaction::from_transaction(stored_transaction, ...)
```

Common metadata such as hash, authorization keys, size estimate, gas limit, and
cost is derived directly from `Transaction`. For EVM:

- the initiator is `InitiatorAddr::Eoa(transaction.from())`, derived on demand,
- the transaction lane is currently the last configured Wasm lane,
- the gas limit is the Ethereum transaction gas limit,
- the maximum cost is
  `ceil(gas_limit * effective_gas_price_wei / [evm].wei_per_mote)`,
- payment is treated as standard-payment-like,
- custom payment and refund-purse setup are skipped.

Configuration compliance is enforced by the acceptor through
`MetaTransaction::is_config_compliant`. Finalized block execution expects block
contents to have passed those checks and does not duplicate the acceptor's EVM
enablement, signature, TTL, chain ID, base-fee, or priority-fee validation.

Runtime still checks the payment/accounting conditions that depend on current
state. If the EVM sender cannot cover the required balance, or if execution is
otherwise disallowed by the shared accounting loop, runtime stores an
`ExecutionResult::Evm` with a failure receipt, zero cost, zero consumed amount,
and no EVM execution effects. The EVM receipt status is typed; EVM receipts do
not persist a free-form error string for revert, halt, or accounting
precondition failure.

When execution proceeds:

1. Runtime resolves the EVM origin into a concrete payer
   (`BalanceIdentifier::Account` for linked Casper accounts or
   `BalanceIdentifier::Purse` for EVM-native identities) and creates a
   processing hold against that payer.
2. Runtime enters the shared execution `match` through the `_ if is_evm` arm.
3. Runtime checks out a tracking copy at the current scratch state root.
4. Runtime builds an EVM block context from Casper block data:
   - block height,
   - block timestamp,
   - deterministic proposer-derived beneficiary,
   - `[evm].block_gas_limit`,
   - `[evm].base_fee * [evm].wei_per_mote`.
5. Runtime calls `casper-executor-evm`.
6. `revm` executes EVM account, nonce, code, storage, log, create, and value
   transfer semantics entirely in wei. Signed transaction values are passed
   into `revm` unchanged after whole-mote ingress validation, while unchecked
   call simulations may use arbitrary wei values. Casper purse balances are
   multiplied by `[evm].wei_per_mote` when exposed to `BALANCE`,
   `SELFBALANCE`, and EVM value-transfer accounting. The `BASEFEE` opcode observes
   `[evm].base_fee * [evm].wei_per_mote`, denominated in wei per EVM gas.
7. The executor resolves final changed-account balances back to motes, reports
   whole-mote losses from EVM burns and quantization, and runtime reduces mint's
   total supply by that amount on the same tracking copy before committing its
   effects into scratch global state.
8. `ExecutionArtifactBuilder` records the EVM receipt, EVM effects, and the
   consumed amount.
9. Runtime clears the processing hold.
10. Runtime applies Casper refund handling.
11. Runtime applies Casper fee handling.
12. Runtime stores `ExecutionResult::Evm`.

The executor always disables `revm` gas fee balance mutation. Casper runtime
owns fee and refund policy.

## Fee And Refund Policy

EVM transactions deliberately use Casper chain-level fee and refund policy,
rather than silently emulating Ethereum's full gas escrow semantics. The
chainspec's configured `refund_handling` and `fee_handling` apply to both EVM
and native Casper transactions.

Runtime computes:

```text
base_fee_wei = [evm].base_fee * [evm].wei_per_mote
effective_gas_price_wei = transaction.effective_gas_price(base_fee_wei)
maximum_fee_per_gas_wei = transaction.maximum_fee_per_gas()
max_fee_amount_motes = ceil(gas_limit * maximum_fee_per_gas_wei / [evm].wei_per_mote)
```

The current chainspec base fee and conversion ratio are:

```text
[evm].base_fee = 5_000 motes per EVM gas
[evm].wei_per_mote = 1_000_000_000 wei per mote
```

A standard 21,000-gas transfer costs 0.105 CSPR. At the current
`evm.block_gas_limit` of 30,000,000 gas, filling the EVM block gas limit costs
150 CSPR:

```text
21,000 gas * 5,000 motes/gas = 105,000,000 motes = 0.105 CSPR
30,000,000 gas * 5,000 motes/gas = 150,000,000,000 motes = 150 CSPR
```

For legacy and [EIP-2930][eip-2930] transactions, the effective gas price is
the signed gas price, which signed transactions must set exactly to the base
fee. For [EIP-1559][eip-1559] and [EIP-7702][eip-7702], the acceptor rejects a
positive effective priority fee because Casper does not order transactions by
that signal. A non-zero signed priority cap remains valid when
`max_fee_per_gas == base_fee`, matching the fallback transaction shape emitted
by MetaMask for custom networks.

Access-list entries add gas that must be payable before execution starts:
each entry prepays 2,400 gas for its address and 1,900 gas for each storage
key, and `revm` treats those addresses and slots as warm during execution.
For transactions with a non-empty access list, node admission compares the gas
limit against the full intrinsic gas (base stipend, calldata, contract
creation, access list, and authorizations). It rejects shortfalls before
packing because a `revm` transaction-validation failure during block execution
would abort the block.

The maximum fee is held from the resolved EVM payer. After execution:

- Successful and reverted execution consume
  `ceil(gas_used * effective_gas_price_wei / [evm].wei_per_mote)`.
- An exceptional halt consumes the full gas limit at the base fee.
- The unconsumed portion is processed through Casper `RefundHandling`.
- The final fee is processed through Casper `FeeHandling`.

In the shared accounting loop, EVM cost is already expressed as motes. Refund
calculation therefore uses `cost_to_use()` with an effective runtime gas price
of `1` for the refund-mode call, instead of multiplying by Casper's current
native transaction gas price again. This prevents double scaling while still
allowing `RefundHandling::{NoRefund,Burn,Refund}` and
`FeeHandling::{NoFee,Burn,PayToProposer,Accumulate}` to apply uniformly.

This policy can intentionally differ from Ethereum. Standard Ethereum receipts
expose `gasUsed` and `effectiveGasPrice`, but have no field for a Casper
partial-refund penalty. When the chainspec does not fully return unused gas and
maximum-fee headroom, tools deriving the transaction fee as
`gasUsed * effectiveGasPrice` can report a value smaller than the sender's
actual debit. `FeeHandling::NoFee` can create the opposite discrepancy, while
the other fee-handling variants may route the charge differently from
Ethereum's base-fee burn without changing the sender's debit. Wallets that
query `eth_getBalance` after confirmation will receive the authoritative
balance, but wallets, explorers, and accounting tools that project balances or
fees from the receipt may show confusing or inconsistent values. This tradeoff
should be revisited if strict Ethereum fee semantics become a compatibility
requirement.

EVM does not support Casper custom payment or refund-purse selection in this
prototype. That is intentional: Ethereum payloads do not carry Casper payment
code, but the chain still owns fee and refund policy. The EVM sender's main
purse is the payer for the processing hold, refund calculation, and final fee
handling.

## Global State Layout

EVM state is stored in Casper global state using typed keys and values:

- `Key::Evm(EvmAddr::Account(Address))` stores a minimal identity pointer as
  `StoredValue::CLValue(Key::Account(AccountHash))` for linked Casper accounts
  or `StoredValue::CLValue(Key::URef(URef))` for EVM-native accounts.
- `Key::Evm(EvmAddr::Nonce(Address))` stores `StoredValue::CLValue(u64)`.
- `Key::Evm(EvmAddr::CodeHash(Address))` stores
  `StoredValue::CLValue(evm::Hash)`.
- `Key::Evm(EvmAddr::ByteCode(Hash))` stores
  `StoredValue::ByteCode(ByteCode)`.
- `Key::Evm(EvmAddr::Storage(StorageAddr))` stores
  `StoredValue::CLValue(U256)`.

`StoredValue::Evm` is not part of the current layout.

Balances are Casper purse balances, persisted in motes. EVM balance reads
resolve either the linked Casper account main purse or the EVM-native purse,
read `Key::Balance(main_purse.addr())`, and multiply the result by
`[evm].wei_per_mote` before exposing it to `revm`.

After execution, the executor quantizes final changed-account balances once
using `balance_wei / wei_per_mote`.
Before writing state, it compares the original balances of affected Casper
purses, scaled to wei, with final EVM balances, counting each purse once and
accounting for selfdestruct pruning. Their checked difference tracks explicit
EVM burns, while final purse balance remainders track rounding losses separately.
Selfdestruct prunes only records that exist in the tracking copy: contracts
created and destroyed within one execution may never have persisted records,
and scratch-state commits reject pruning absent keys.
An increase in aggregate EVM balances is rejected before state writes. Both
loss components are kept private in `ExecutionOutcome` in wei.
`ExecutionOutcome::supply_reduction_motes()` combines them before converting at
the configured rate, returning an error on overflow, a zero conversion rate, or
a combined loss that is not divisible by `wei_per_mote`.
Final wei remainders alone do not have to sum to a whole mote because EVM
execution may already have burned value.
Contract runtime passes that amount to mint's `reduce_total_supply` entry point
on the same tracking copy as the EVM state writes. The executor does not itself
reduce total supply, and this accounting is not part of the Ethereum receipt.

Genesis does not create EVM account records for Casper genesis accounts.
Funding an EVM identity is explicit: a native Casper transfer can use a
20-byte `evm::Address` as its `target` argument when `[evm].enabled = true`.
If `Key::Evm(EvmAddr::Account(address))` already exists, the transfer credits
the linked account or purse. If it does not exist, the transfer writes an
EVM-native identity pointing to `evm::deterministic_purse(address)`, initializes
`Nonce(address)` to `0`, initializes `CodeHash(address)` to
`EMPTY_CODE_HASH`, initializes that deterministic purse with a zero balance,
then transfers the requested motes into it. Transfer records keep the Casper
transfer schema unchanged: `to` is `None`, and `target` is the EVM account's
backing purse.

When a signed EVM transaction is executed for an address without a linked Casper
identity, contract runtime uses the transaction approval to recover the
secp256k1 public key before invoking the EVM executor. If the corresponding
`Key::Account(account_hash)` already exists and no established EVM-native
identity conflicts with it, `EvmAddr::Account(address)` is written as a bridge
to that Casper account. If no Casper account exists, contract runtime creates a
Casper account for that account hash backed by
`evm::deterministic_purse(address)`, then writes the bridge. EVM addresses
created by contract creation or normal runtime effects are not forced to have an
account hash; they remain EVM-native purse identities.

## Receipts

Runtime stores EVM receipts in `ExecutionResult::Evm`.

The receipt currently contains:

- typed status: `Success`, `Revert`, or `Halt(reason)`,
- gas used,
- effective gas price,
- created contract address,
- logs.

Sidecar maps the typed receipt status to Ethereum JSON-RPC receipt status:
`Success` becomes `0x1`; `Revert` and `Halt(_)` become `0x0`. The typed
Casper receipt keeps the extra distinction between revert and exceptional
halt, but Ethereum receipt projection remains compatible with standard tools.

`ExecutionResult::Evm` stores the Casper accounting fields needed by existing
execution APIs: initiator, limit, cost, refund, current price, size estimate,
effects, and receipt. It does not store an `error_message`; EVM failure detail
lives in the typed receipt status.

Block-derived Ethereum JSON-RPC fields are not persisted in the receipt.
Sidecar derives those fields from execution info and block transaction order:

- block hash,
- block number,
- transaction index,
- cumulative gas used,
- log indexes,
- logs bloom,
- removed flag.

## Read-only EVM Calls

`eth_call` uses the node binary-port `TrySpeculativeExec` command, not
`TryAcceptTransaction` submission.

Sidecar constructs a `Transaction::Evm` with
`evm::Transaction::new_unsigned_call`, which carries:

- chain ID,
- `from`,
- `to`,
- `value`,
- input bytes,
- gas limit,
- gas price.

Node handles the request only when speculative execution is enabled for the binary port.
The unsigned call still passes EVM config compliance checks, including EVM
enablement, chain ID, gas price, and block gas limit. It only
skips signature verification because read-only `eth_call` requests are not
signed Ethereum transactions. The transaction acceptor still rejects this
marker shape so unsigned calls cannot be submitted through `TryAcceptTransaction`.
Contract runtime checks out state at the requested/latest block,
runs `casper-executor-evm` with:

- `ExecuteKind::Call`,
- `CallValidation::UncheckedSimulation`,

and returns output, receipt status, and gas used in
`EvmSpeculativeExecutionResult`, carried by the contract-runtime
`SpeculativeExecutionResult::Evm` variant.
The tracking-copy effects are discarded.

## Block Hashes

The executor exposes `BLOCK_HASH_HISTORY`, mirroring revm's 256-block Ethereum
`BLOCKHASH` window. `CasperDb` uses its data-access-layer handle to open a
short-lived read transaction against the already-open node block store and
look up an indexed Casper block header by height. The stored Casper `BlockHash`
is converted to revm's hash type at that boundary; no recent-hash map is
preloaded by contract runtime or binary port.

The EIP-2935 predeploy exposes the standard 8191-block lookup window at
`0x0000F90827F1C53a10cb7A02335B175320002935`. `CasperEvmPrecompiles`
intercepts direct `CALL` and `STATICCALL` operations, validates the standard
32-byte block-number input and range, then uses the same indexed-header lookup.
A valid but absent header returns zero. Current, future, too-old, and malformed
requests revert. Block-store errors fail execution.

The native lookup does not execute the installed runtime bytecode, but charges
what it charges, including its warm or cold `SLOAD` (see
[Gas for native system-contract calls](#gas-for-native-system-contract-calls)).
Normal call and address-access costs still apply, and the address is not
pre-warmed. `DELEGATECALL` and `CALLCODE` continue to
execute the deployed bytecode against their alternate storage context, while
`EXTCODE*` observes the exact standard runtime.

Casper does not maintain EIP-2935 history in Global State. Retained ancestors,
including blocks predating activation, are visible immediately through LMDB;
there is no gradual 8191-block fill period and no contract-storage proof of the
history. Before executing a finalized block containing an EVM transaction,
contract runtime verifies the full applicable 8191-header range in one
block-store read transaction. Missing history prevents execution and
transitions the node to catch-up. Speculative execution has no preflight and
returns zero for locally missing valid history.

## Chain ID

The current local devnet EVM chain ID is:

```text
0x435350ff
```

That is the Casper namespace prefix plus the local-network namespace. Sidecar
reports it through `eth_chainId`, and node requires signed EVM transactions to
carry the same value.

## Reproducing With Foundry

The following flow deploys and calls the EVM `Counter` fixture through
`casper-sidecar`.

### Prerequisites

Install the usual node build dependencies plus Foundry:

```bash
forge --version
cast --version
```

Set shell variables for the local checkouts used below:

```bash
export CASPER_NODE_WORKSPACE=/path/to/casper-node
export CASPER_SIDECAR_WORKSPACE=/path/to/casper-sidecar
```

The sidecar workspace must be patched to the node workspace because these EVM
types are unreleased. In `$CASPER_SIDECAR_WORKSPACE/Cargo.toml`:

```toml
[patch."https://github.com/casper-network/casper-node.git"]
casper-binary-port = { path = "/path/to/casper-node/binary_port" }
casper-types = { path = "/path/to/casper-node/types" }
```

If the node workspace path changes, update the patch paths.

### Build Node And Sidecar

From the node workspace:

```bash
cargo build -p casper-node --bin casper-node
```

From the sidecar workspace:

```bash
cd "$CASPER_SIDECAR_WORKSPACE"
cargo build -p casper-sidecar
```

### Install And Configure Devnet

`casper-devnet` is a separate development tool. It is not part of this
`casper-node` repository, so `cargo run -- ...` only works from a
`casper-devnet` checkout, not from this workspace.

The devnet tool needs a custom asset named `evm` that points at the debug node
and sidecar binaries built above. Use the EVM-specific chainspec and node config
from `resources/evm`. They enable EVM execution, addressable entities, and
speculative execution and contain the higher temporary request limits required
by sidecar until its caching is improved.

From a separate `casper-devnet` checkout, register the asset with:

```bash
cd /path/to/casper-devnet
cargo run -- assets add evm \
    --casper-node "$CASPER_NODE_WORKSPACE/target/debug/casper-node" \
    --casper-sidecar "$CASPER_SIDECAR_WORKSPACE/target/debug/casper-sidecar" \
    --chainspec "$CASPER_NODE_WORKSPACE/resources/evm/chainspec.toml" \
    --node-config "$CASPER_NODE_WORKSPACE/resources/evm/config-example.toml" \
    --sidecar-config "$CASPER_SIDECAR_WORKSPACE/resources/example_configs/default_rpc_only_config.toml"
```

If `casper-devnet` is already installed on `PATH`, the equivalent command is:

```bash
casper-devnet assets add evm \
    --casper-node "$CASPER_NODE_WORKSPACE/target/debug/casper-node" \
    --casper-sidecar "$CASPER_SIDECAR_WORKSPACE/target/debug/casper-sidecar" \
    --chainspec "$CASPER_NODE_WORKSPACE/resources/evm/chainspec.toml" \
    --node-config "$CASPER_NODE_WORKSPACE/resources/evm/config-example.toml" \
    --sidecar-config "$CASPER_SIDECAR_WORKSPACE/resources/example_configs/default_rpc_only_config.toml"
```

Register the asset once for a given set of paths. Rebuilding the node or
sidecar binaries does not require re-adding the asset as long as the asset
points at those debug binary paths. You can inspect the installed custom asset
with:

```bash
casper-devnet assets path evm
```

If the asset already exists and needs different paths, remove or recreate the
existing custom asset directory first, then run `assets add` again.

### Start Devnet

After the `evm` asset is registered, start the network from any directory where
the `casper-devnet` binary is available:

```bash
casper-devnet start --custom-asset evm --force-setup
```

The `evm` custom asset uses the debug node binary from
`$CASPER_NODE_WORKSPACE` and the debug sidecar binary from
`$CASPER_SIDECAR_WORKSPACE`.

Devnet is not yet fully aware of the new EVM variants, so it can log SSE decode
warnings after EVM transactions are accepted or included in blocks. Those
warnings do not block this JSON-RPC validation flow.

### Devnet User

Use the deterministic devnet `user-1` secp256k1 key:

```text
private key: 0xb6cc5d5faa7c3c37db4bf9a1566023aaa9a1d716fe78ed1a6fb79a690b9400e8
EVM address: 0x24790C4849cCAE43c0c1749e2C5b8d00Cc63AB80
```

Confirm sidecar and account state:

```bash
curl -s -X POST http://127.0.0.1:11101/rpc \
    -H 'content-type: application/json' \
    --data '{"jsonrpc":"2.0","id":1,"method":"eth_chainId","params":[]}'

curl -s -X POST http://127.0.0.1:11101/rpc \
    -H 'content-type: application/json' \
    --data '{"jsonrpc":"2.0","id":1,"method":"eth_getTransactionCount","params":["0x24790C4849cCAE43c0c1749e2C5b8d00Cc63AB80","latest"]}'

casper-cli account balance devnet:user-1
```

Expected initial values on a fresh devnet:

```text
eth_chainId: 0x435350ff
eth_getTransactionCount: 0x0
```

### No EVM Prefund Required

Do not fund the 20-byte EVM address before deploying. The first EVM transaction
from `user-1` recovers the secp256k1 public key, resolves the existing Casper
account, and writes the `EvmAddr::Account` identity link during execution. A
native transfer to a missing 20-byte target is still supported, but that path
creates an EVM-native purse identity instead of demonstrating Casper account
linking.

### Deploy Counter

From the node workspace:

```bash
forge create --broadcast \
    --rpc-url http://127.0.0.1:11101/rpc \
    --private-key 0xb6cc5d5faa7c3c37db4bf9a1566023aaa9a1d716fe78ed1a6fb79a690b9400e8 \
    --legacy \
    --gas-price 5000000000000 \
    --gas-limit 3000000 \
    --nonce 0 \
    smart_contracts/evm_contracts/Counter.sol:Counter
```

The explicit `--legacy` example keeps the transaction shape simple. The RPC
surface also supports gas estimation and dynamic-fee helpers. Casper accepts
[EIP-1559][eip-1559] transactions when their effective priority fee is zero,
including a non-zero priority cap when `max_fee_per_gas == base_fee`.
Passing an explicit legacy gas price equal to
`[evm].base_fee * [evm].wei_per_mote` avoids both underpriced transactions and
positive effective priority fees.

Expected output:

```text
Deployer: 0x24790C4849cCAE43c0c1749e2C5b8d00Cc63AB80
Deployed to: 0x6c0704679CA22b83778Ef815607359cf6F5352B6
Transaction hash: <deployment transaction hash>
```

Forge may create local `cache/` and `out/` directories. They are build
artifacts and should not be committed.

The corresponding receipt should contain:

```text
status             0x1
contractAddress    0x6c0704679ca22b83778ef815607359cf6f5352b6
gasUsed            <non-zero gas used>
effectiveGasPrice  0x48c27395000
```

### Read Counter

```bash
cast call 0x6c0704679CA22b83778Ef815607359cf6F5352B6 \
    'get()(uint256)' \
    --rpc-url http://127.0.0.1:11101/rpc
```

Expected output:

```text
0
```

### Increment Counter

```bash
export COUNTER_ADDRESS=0x6c0704679CA22b83778Ef815607359cf6F5352B6

cast send "$COUNTER_ADDRESS" \
    'increment()' \
    --rpc-url http://127.0.0.1:11101/rpc \
    --private-key 0xb6cc5d5faa7c3c37db4bf9a1566023aaa9a1d716fe78ed1a6fb79a690b9400e8 \
    --legacy \
    --gas-price 5000000000000 \
    --gas-limit 100000 \
    --nonce 1
```

Expected receipt highlights:

```text
status               1 (success)
type                 0
effectiveGasPrice    5000000000000
gasUsed              <non-zero gas used, including the event LOG cost>
to                   0x6c0704679CA22b83778Ef815607359cf6F5352B6
transactionHash      0x042ff975ec4b8fa8012f486bb7bd930e69978782b8b3c107ca2a276a43d7f293
```

`increment()` emits:

```solidity
event CounterIncremented(address indexed caller, uint256 newValue);
```

For the deterministic devnet key, the increment receipt should include one log
emitted by `$COUNTER_ADDRESS`. Sidecar currently exposes emitted events through
`eth_getTransactionReceipt`, so receipt-oriented tooling can see and verify the
event:

```bash
export INCREMENT_TX_HASH=0x042ff975ec4b8fa8012f486bb7bd930e69978782b8b3c107ca2a276a43d7f293

cast receipt "$INCREMENT_TX_HASH" \
    --rpc-url http://127.0.0.1:11101/rpc \
    --json | jq '.logs[0]'

cast sig-event 'CounterIncremented(address,uint256)'
```

Expected event checks:

```text
log.address == $COUNTER_ADDRESS
log.topics[0] == 0x59950fb23669ee30425f6d79758e75fae698a6c88b2982f2980638d8bcd9397d
log.topics[1] == 0x00000000000000000000000024790c4849ccae43c0c1749e2c5b8d00cc63ab80
log.data      == 0x0000000000000000000000000000000000000000000000000000000000000001
```

That is enough for tools that validate a known transaction receipt. Generic
Ethereum event discovery, for example `cast logs`, ethers.js filters, or
web3.js filter polling, also needs sidecar support for `eth_getLogs` and the
filter/subscription RPCs listed in the current caveats.

### Read Counter Again

```bash
cast call 0x6c0704679CA22b83778Ef815607359cf6F5352B6 \
    'get()(uint256)' \
    --rpc-url http://127.0.0.1:11101/rpc
```

Expected output:

```text
1
```

### Verify EIP-7702 Set-Code

The deployed `Counter` contract can also be used as the delegate target for an
[EIP-7702][eip-7702] set-code transaction. This verifies the full path through
off-the-shelf Ethereum tooling:

- `cast wallet sign-auth` signs the authorization tuple.
- `cast send --auth` submits a type `0x04` transaction through
  `eth_sendRawTransaction`.
- `cast receipt` sees the projected receipt as `type: 0x4`.
- A later transaction without `--auth` still executes the delegated code,
  proving the delegation persisted in EVM state.

Use `user-1` as the fee payer and a separate authority EOA as the account
whose code is delegated. The authority key does not need to be funded; it only
signs the EIP-7702 authorization. The `user-1` account pays for the transaction.

```bash
export RPC_URL=http://127.0.0.1:11101/rpc
export USER_PRIVATE_KEY=0xb6cc5d5faa7c3c37db4bf9a1566023aaa9a1d716fe78ed1a6fb79a690b9400e8
export USER_ADDRESS=0x24790C4849cCAE43c0c1749e2C5b8d00Cc63AB80

export AUTHORITY_PRIVATE_KEY=0x59c6995e998f97a5a0044966f0945381cf28caaa54a7dc353d821cabcd789def
export AUTHORITY_ADDRESS=$(cast wallet address --private-key "$AUTHORITY_PRIVATE_KEY")
export COUNTER_ADDRESS=0x6c0704679CA22b83778Ef815607359cf6F5352B6

export USER_NONCE=$(cast nonce "$USER_ADDRESS" --rpc-url "$RPC_URL")
```

On a fresh devnet where the deploy and increment examples above were run,
`USER_NONCE` should be `2`. If only the deployment was run, it should be `1`.
The authority nonce should be `0` before its first authorization:

```bash
cast nonce "$AUTHORITY_ADDRESS" --rpc-url "$RPC_URL"
```

Expected output:

```text
0
```

Sign the authorization for the authority account to delegate to the deployed
`Counter` code. The chain ID is the decimal form of `0x435350ff`.

```bash
export SET_CODE_AUTH=$(cast wallet sign-auth "$COUNTER_ADDRESS" \
    --private-key "$AUTHORITY_PRIVATE_KEY" \
    --chain 1129533695 \
    --nonce 0)
```

Submit the set-code transaction. Do not pass `--legacy`; the authorization list
causes Foundry to build an EIP-7702 transaction. Pass
`--priority-gas-price 0` because Casper rejects positive effective priority
fees. Non-zero caps are accepted only when the maximum total fee leaves no tip
headroom.

```bash
cast send "$AUTHORITY_ADDRESS" \
    'increment()' \
    --rpc-url "$RPC_URL" \
    --private-key "$USER_PRIVATE_KEY" \
    --auth "$SET_CODE_AUTH" \
    --gas-price 5000000000000 \
    --priority-gas-price 0 \
    --gas-limit 300000 \
    --nonce "$USER_NONCE" \
    --json | tee /tmp/casper-eip7702-set-code.json
```

Expected receipt checks:

```bash
export SET_CODE_TX_HASH=$(jq -r .transactionHash /tmp/casper-eip7702-set-code.json)

cast receipt "$SET_CODE_TX_HASH" \
    --rpc-url "$RPC_URL" \
    --json | tee /tmp/casper-eip7702-set-code-receipt.json

jq '{type,status,gasUsed,effectiveGasPrice,from,to,logs: [.logs[] | {address,topics,data}]}' \
    /tmp/casper-eip7702-set-code-receipt.json
```

Expected highlights:

```text
type               0x4
status             0x1
effectiveGasPrice  0x48c27395000
from               0x24790c4849ccae43c0c1749e2c5b8d00cc63ab80
to                 $AUTHORITY_ADDRESS
logs[0].address    $AUTHORITY_ADDRESS
logs[0].topics[0]  0x59950fb23669ee30425f6d79758e75fae698a6c88b2982f2980638d8bcd9397d
logs[0].topics[1]  0x00000000000000000000000024790c4849ccae43c0c1749e2c5b8d00cc63ab80
logs[0].data       0x0000000000000000000000000000000000000000000000000000000000000001
```

Reading `get()` through the authority address should now execute delegated
`Counter` code and return `1`. The deployed `Counter` contract has separate
storage; the authority's counter starts from zero even if the original
`Counter` was incremented earlier.

```bash
cast call "$AUTHORITY_ADDRESS" \
    'get()(uint256)' \
    --rpc-url "$RPC_URL"

cast nonce "$AUTHORITY_ADDRESS" --rpc-url "$RPC_URL"
```

Expected output:

```text
1
1
```

Finally, prove that the delegation persists after the set-code transaction by
calling the authority again with a normal legacy transaction and no
authorization list:

```bash
export USER_NONCE=$((USER_NONCE + 1))

cast send "$AUTHORITY_ADDRESS" \
    'increment()' \
    --rpc-url "$RPC_URL" \
    --private-key "$USER_PRIVATE_KEY" \
    --legacy \
    --gas-price 5000000000000 \
    --gas-limit 100000 \
    --nonce "$USER_NONCE" \
    --json | tee /tmp/casper-eip7702-persisted-delegation.json

cast call "$AUTHORITY_ADDRESS" \
    'get()(uint256)' \
    --rpc-url "$RPC_URL"
```

Expected output from the final `cast call`:

```text
2
```

### Confirm Fees

The native transfer debits devnet `user-1` and credits the EVM identity's
deterministic backing purse. EVM transaction fees are charged from that EVM
backing purse, not from `user-1`'s Casper account purse:

```bash
casper-cli account balance devnet:user-1
```

With `--gas-price 5000000000000`, every 1,000 gas consumed is 0.005 CSPR.
The final charge also depends on the chainspec's `refund_handling`: unused gas
and maximum-fee headroom are not necessarily returned in full. The resulting
fee is processed according to `fee_handling`.

## Useful Checks

Node workspace:

```bash
cargo check -p casper-node --bin casper-node
cargo test -p casper-binary-port --lib
```

Sidecar workspace:

```bash
cd "$CASPER_SIDECAR_WORKSPACE"
cargo test -p casper-rpc-sidecar eth --lib
cargo build -p casper-sidecar
```

## Current Caveats

- `casper-devnet` SSE parsing is not yet updated for new EVM variants.
- `eth_getBlockByNumber` is not a complete Ethereum block projection: full
  transaction objects, blob fields, and several Ethereum consensus-derived
  fields are missing or Casper-specific.
- Sidecar derives receipt fields from stored `ExecutionResult::Evm` and block
  metadata; efficient historical log indexing is not implemented.
- EVM call and nonce support are latest/pending only in sidecar.
- State inspection and fee-estimation RPCs such as `eth_getBalance`,
  `eth_getCode`, `eth_getStorageAt`, `eth_estimateGas`, and `eth_feeHistory`
  are not implemented yet.
- EVM support is currently a prototype path and still uses local sidecar
  patches for unreleased node types.

[eip-55]: https://eips.ethereum.org/EIPS/eip-55
[eip-155]: https://eips.ethereum.org/EIPS/eip-155
[eip-2718]: https://eips.ethereum.org/EIPS/eip-2718
[eip-2929]: https://eips.ethereum.org/EIPS/eip-2929
[eip-2930]: https://eips.ethereum.org/EIPS/eip-2930
[eip-1559]: https://eips.ethereum.org/EIPS/eip-1559
[eip-1153]: https://eips.ethereum.org/EIPS/eip-1153
[eip-4844]: https://eips.ethereum.org/EIPS/eip-4844
[eip-5656]: https://eips.ethereum.org/EIPS/eip-5656
[eip-6780]: https://eips.ethereum.org/EIPS/eip-6780
[eip-7516]: https://eips.ethereum.org/EIPS/eip-7516
[eip-2537]: https://eips.ethereum.org/EIPS/eip-2537
[eip-2935]: https://eips.ethereum.org/EIPS/eip-2935
[eip-2935-gas-costs]: https://eips.ethereum.org/EIPS/eip-2935#gas-costs
[eip-4788]: https://eips.ethereum.org/EIPS/eip-4788
[eip-6110]: https://eips.ethereum.org/EIPS/eip-6110
[eip-7002]: https://eips.ethereum.org/EIPS/eip-7002
[eip-7251]: https://eips.ethereum.org/EIPS/eip-7251
[eip-7549]: https://eips.ethereum.org/EIPS/eip-7549
[eip-7569]: https://eips.ethereum.org/EIPS/eip-7569
[eip-7600]: https://eips.ethereum.org/EIPS/eip-7600
[eip-7623]: https://eips.ethereum.org/EIPS/eip-7623
[eip-7642]: https://eips.ethereum.org/EIPS/eip-7642
[eip-7685]: https://eips.ethereum.org/EIPS/eip-7685
[eip-7691]: https://eips.ethereum.org/EIPS/eip-7691
[eip-7702]: https://eips.ethereum.org/EIPS/eip-7702
[eip-7840]: https://eips.ethereum.org/EIPS/eip-7840
[execution-apis]: https://ethereum.github.io/execution-apis/
[geth-pubsub]: https://geth.ethereum.org/docs/interacting-with-geth/rpc/pubsub

[eip-7607]: https://eips.ethereum.org/EIPS/eip-7607
[eip-7823]: https://eips.ethereum.org/EIPS/eip-7823
[eip-7825]: https://eips.ethereum.org/EIPS/eip-7825
[eip-7883]: https://eips.ethereum.org/EIPS/eip-7883
[eip-7939]: https://eips.ethereum.org/EIPS/eip-7939
[eip-7951]: https://eips.ethereum.org/EIPS/eip-7951
[eip-7910]: https://eips.ethereum.org/EIPS/eip-7910
