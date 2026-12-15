//! Casper EVM precompile provider.

use std::collections::BTreeMap;

use casper_storage::{
    eip2935::{self, BLOCK_HASH_HISTORY_ADDRESS},
    eip4788::{self, BEACON_ROOTS_ADDRESS},
    global_state::{error::Error as GlobalStateError, state::StateReader},
};
use casper_types::{evm::HASH_LENGTH, EvmSystemContractCosts, Key, StoredValue};
use revm::{
    context_interface::{
        journaled_state::JournalLoadError, Block as _, Cfg, ContextError, ContextTr, JournalTr,
    },
    handler::{EthPrecompiles, PrecompileProvider},
    interpreter::{CallInputs, CallScheme, Gas, InstructionResult, InterpreterResult},
    primitives::{hardfork::SpecId, Address, AddressSet, Bytes, StorageKey, B256, U256},
};

use crate::{db::CasperDb, tx, DbError};

/// Ethereum precompiles executing with access to Casper-backed state.
#[derive(Clone, Debug)]
pub(crate) struct CasperEvmPrecompiles {
    eth: EthPrecompiles,
    system_contract_costs: EvmSystemContractCosts,
}

impl CasperEvmPrecompiles {
    pub(crate) fn addresses(&self) -> BTreeMap<String, casper_types::evm::Address> {
        self.eth
            .precompiles
            .inner()
            .iter()
            .map(|(address, precompile)| {
                (
                    precompile.id().name().to_string(),
                    tx::from_revm_address(*address),
                )
            })
            .collect()
    }

    pub(crate) fn new(spec: SpecId, system_contract_costs: EvmSystemContractCosts) -> Self {
        Self {
            eth: EthPrecompiles::new(spec),
            system_contract_costs,
        }
    }

    /// Classifies a direct `CALL` or `STATICCALL` into a natively served system contract.
    ///
    /// Other call schemes run the installed bytecode instead.
    fn native_call<CTX: ContextTr>(
        &self,
        context: &mut CTX,
        inputs: &CallInputs,
    ) -> Option<NativeCall> {
        let address = inputs.bytecode_address;
        if inputs.target_address != address
            || !matches!(inputs.scheme, CallScheme::Call | CallScheme::StaticCall)
        {
            return None;
        }
        if address == tx::to_revm_address(BEACON_ROOTS_ADDRESS) {
            let input = inputs.input.bytes(context);
            return Some(beacon_roots_call(&self.system_contract_costs, &input));
        }
        if address == tx::to_revm_address(BLOCK_HASH_HISTORY_ADDRESS) {
            // Copy the input before borrowing the database mutably. The input may be backed by
            // revm's shared memory buffer.
            let input = inputs.input.bytes(context);
            let block_number = context.block().number();
            return Some(block_hash_history_call(
                &self.system_contract_costs,
                &input,
                block_number,
            ));
        }
        None
    }
}

/// A native system-contract call, decided from its input and the block number alone so that it
/// can be charged before any host work.
#[derive(Debug, PartialEq, Eq)]
struct NativeCall {
    /// Gas charged besides the storage read.
    cost: u64,
    /// The predeploy's storage slot that the installed bytecode reads for this request. `None`
    /// when the bytecode rejects the request before reading storage.
    slot: Option<StorageKey>,
    /// Height of the block hash to return. `None` reverts.
    block_hash_height: Option<u64>,
}

impl NativeCall {
    fn revert(cost: u64) -> Self {
        Self {
            cost,
            slot: None,
            block_hash_height: None,
        }
    }
}

/// Classifies an EIP-4788 request.
///
/// Casper does not support Ethereum beacon-chain roots and records none, so every request
/// reverts. That is EIP-4788's answer for a timestamp without a stored root, and it is what the
/// installed bytecode returns when run against Casper state. Each request is charged what that
/// bytecode charges, including the read of the timestamp's slot. The revert undoes that read's
/// warm access, so a repeated request pays the cold price again, as it does through the bytecode.
fn beacon_roots_call(costs: &EvmSystemContractCosts, input: &[u8]) -> NativeCall {
    if input.len() != HASH_LENGTH {
        return NativeCall::revert(costs.beacon_roots_invalid_input);
    }
    let timestamp = U256::from_be_slice(input);
    if timestamp.is_zero() {
        return NativeCall::revert(costs.beacon_roots_zero_timestamp);
    }
    NativeCall {
        cost: costs.beacon_roots_unknown_timestamp,
        slot: Some(timestamp % U256::from(eip4788::HISTORY_BUFFER_LENGTH)),
        block_hash_height: None,
    }
}

/// Classifies an EIP-2935 request, in the order the installed bytecode checks it.
fn block_hash_history_call(
    costs: &EvmSystemContractCosts,
    input: &[u8],
    block_number: U256,
) -> NativeCall {
    if input.len() != HASH_LENGTH {
        return NativeCall::revert(costs.block_hash_history_invalid_input);
    }
    let height = U256::from_be_slice(input);
    if height >= block_number {
        return NativeCall::revert(costs.block_hash_history_future_block);
    }
    if block_number - height > U256::from(eip2935::HISTORY_BUFFER_LENGTH) {
        return NativeCall::revert(costs.block_hash_history_expired_block);
    }
    let slot = Some(height % U256::from(eip2935::HISTORY_BUFFER_LENGTH));
    NativeCall {
        cost: costs.block_hash_history_lookup,
        slot,
        // Block numbers fit in u64, so a height below the current block does too, and this
        // never reverts.
        block_hash_height: u64::try_from(height).ok(),
    }
}

/// EIP-2929 prices of an `SLOAD`, as the active spec's gas parameters set them.
#[derive(Clone, Copy, Debug)]
struct SloadCost {
    warm: u64,
    cold_surcharge: u64,
}

/// Result of loading a storage slot through the journal.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SlotLoad {
    Warm,
    Cold,
    /// The slot was cold and was not loaded, because the call cannot pay the cold surcharge.
    ColdSkipped,
}

/// Host work for a native call, done only after the work is paid for.
trait NativeCallHost {
    /// Loads the predeploy's `slot` through the journal, which records the access as warm for
    /// the rest of the transaction unless the call's frame reverts. With `skip_cold_load`, a cold
    /// slot is left unloaded.
    fn load_slot(&mut self, slot: StorageKey, skip_cold_load: bool) -> Result<SlotLoad, DbError>;

    /// Reads the block hash at `height` from the block store.
    fn block_hash(&mut self, height: u64) -> Result<B256, DbError>;
}

struct ContextHost<'c, CTX> {
    context: &'c mut CTX,
    address: Address,
}

impl<'a, R, S, CTX> NativeCallHost for ContextHost<'_, CTX>
where
    R: StateReader<Key, StoredValue, Error = GlobalStateError> + 'a,
    S: 'a,
    CTX: ContextTr<Db = CasperDb<'a, R, S>>,
{
    fn load_slot(&mut self, slot: StorageKey, skip_cold_load: bool) -> Result<SlotLoad, DbError> {
        // The load exists to record the warm access; the value read is ignored. revm's journal
        // has no way to warm a slot without loading it, so loading a cold slot reads it from
        // global state, as a cold `SLOAD` does. That read is always of an empty slot: no Casper
        // code path writes the predeploys' storage, since direct calls are served here and
        // `DELEGATECALL` and `CALLCODE` run the bytecode against the caller's storage. The cold
        // surcharge pays for the read. A warm slot is served from the journal without a read.
        //
        // revm loads a call's target account before running the call, so the predeploy's
        // account is in the journal and `ColdLoadSkipped` means only a skipped cold slot.
        match self
            .context
            .journal_mut()
            .sload_skip_cold_load(self.address, slot, skip_cold_load)
        {
            Ok(load) if load.is_cold => Ok(SlotLoad::Cold),
            Ok(_) => Ok(SlotLoad::Warm),
            Err(JournalLoadError::ColdLoadSkipped) => Ok(SlotLoad::ColdSkipped),
            Err(JournalLoadError::DBError(error)) => Err(error),
        }
    }

    fn block_hash(&mut self, height: u64) -> Result<B256, DbError> {
        self.context.db_mut().block_hash_at_height(height)
    }
}

/// Charges `call` and does its host work: reads the slot the installed bytecode would read, then
/// the block hash, if any.
///
/// The slot read is charged as revm charges an `SLOAD`: the warm price before the read, and the
/// cold surcharge if the slot turns out cold. A call that cannot pay halts out of gas before the
/// read it cannot pay for, as revm's own precompiles do: `PrecompileOOG` consumes the frame's
/// regular gas.
fn run_native_call(
    call: NativeCall,
    sload_cost: SloadCost,
    gas_limit: u64,
    reservoir: u64,
    host: &mut impl NativeCallHost,
) -> Result<InterpreterResult, DbError> {
    // Native calls use only regular gas. Keep the frame's reservoir so that EIP-8037
    // accounting is unchanged.
    let mut gas = Gas::new_with_regular_gas_and_reservoir(gas_limit, reservoir);
    let out_of_gas = |mut gas: Gas| {
        gas.spend_all();
        InterpreterResult::new(InstructionResult::PrecompileOOG, Bytes::new(), gas)
    };
    let warm_read = if call.slot.is_some() {
        sload_cost.warm
    } else {
        0
    };
    if !gas.record_regular_cost(call.cost.saturating_add(warm_read)) {
        return Ok(out_of_gas(gas));
    }
    if let Some(slot) = call.slot {
        let skip_cold_load = gas.remaining() < sload_cost.cold_surcharge;
        match host.load_slot(slot, skip_cold_load)? {
            SlotLoad::Warm => {}
            SlotLoad::Cold if gas.record_regular_cost(sload_cost.cold_surcharge) => {}
            SlotLoad::Cold | SlotLoad::ColdSkipped => return Ok(out_of_gas(gas)),
        }
    }
    let Some(height) = call.block_hash_height else {
        return Ok(InterpreterResult::new(
            InstructionResult::Revert,
            Bytes::new(),
            gas,
        ));
    };
    let hash = host.block_hash(height)?;
    Ok(InterpreterResult::new(
        InstructionResult::Return,
        Bytes::copy_from_slice(hash.as_slice()),
        gas,
    ))
}

impl<'a, R, S, CTX> PrecompileProvider<CTX> for CasperEvmPrecompiles
where
    R: StateReader<Key, StoredValue, Error = GlobalStateError> + 'a,
    S: 'a,
    CTX: ContextTr<Db = CasperDb<'a, R, S>>,
{
    type Output = InterpreterResult;

    #[inline(always)]
    fn set_spec(&mut self, spec: <CTX::Cfg as Cfg>::Spec) -> bool {
        <EthPrecompiles as PrecompileProvider<CTX>>::set_spec(&mut self.eth, spec)
    }

    fn run(
        &mut self,
        context: &mut CTX,
        inputs: &CallInputs,
    ) -> Result<Option<Self::Output>, String> {
        let Some(call) = self.native_call(context, inputs) else {
            return <EthPrecompiles as PrecompileProvider<CTX>>::run(
                &mut self.eth,
                context,
                inputs,
            );
        };
        let gas_params = context.cfg().gas_params();
        let sload_cost = SloadCost {
            warm: gas_params.warm_storage_read_cost(),
            cold_surcharge: gas_params.cold_storage_additional_cost(),
        };
        let mut host = ContextHost {
            context: &mut *context,
            address: inputs.bytecode_address,
        };
        let result = run_native_call(
            call,
            sload_cost,
            inputs.gas_limit,
            inputs.reservoir,
            &mut host,
        )
        .unwrap_or_else(|error| {
            // Preserve database errors in revm's typed error channel. Returning a string from
            // this provider would turn the error into `EVMError::Custom`.
            *context.error() = Err(ContextError::Db(error));
            InterpreterResult::new(
                InstructionResult::FatalExternalError,
                Bytes::new(),
                Gas::new_with_regular_gas_and_reservoir(inputs.gas_limit, inputs.reservoir),
            )
        });
        Ok(Some(result))
    }

    #[inline(always)]
    fn warm_addresses(&self) -> &AddressSet {
        self.eth.warm_addresses()
    }

    #[inline(always)]
    fn contains(&self, address: &Address) -> bool {
        self.eth.contains(address)
    }
}

#[cfg(test)]
mod tests {
    use casper_types::EvmSpec;

    use super::*;

    const COSTS: EvmSystemContractCosts = EvmSpec::Osaka.system_contract_costs();
    const SLOAD_COST: SloadCost = SloadCost {
        warm: 100,
        cold_surcharge: 2_000,
    };
    const HASH: B256 = B256::repeat_byte(0x11);
    const RESERVOIR: u64 = 7;

    /// Host whose one slot is warm or cold, recording the work it is asked to do.
    struct RecordingHost {
        slot_is_warm: bool,
        slot_loads: Vec<(StorageKey, bool)>,
        block_hash_reads: Vec<u64>,
    }

    impl NativeCallHost for RecordingHost {
        fn load_slot(
            &mut self,
            slot: StorageKey,
            skip_cold_load: bool,
        ) -> Result<SlotLoad, DbError> {
            self.slot_loads.push((slot, skip_cold_load));
            Ok(match (self.slot_is_warm, skip_cold_load) {
                (true, _) => SlotLoad::Warm,
                (false, false) => SlotLoad::Cold,
                (false, true) => SlotLoad::ColdSkipped,
            })
        }

        fn block_hash(&mut self, height: u64) -> Result<B256, DbError> {
            self.block_hash_reads.push(height);
            Ok(HASH)
        }
    }

    /// Runs a lookup of height 8,192, which reads slot 1, with `gas_limit` gas.
    fn lookup(slot_is_warm: bool, gas_limit: u64) -> (InterpreterResult, RecordingHost) {
        let call = block_hash_history_call(
            &COSTS,
            &U256::from(8_192).to_be_bytes::<32>(),
            U256::from(8_193),
        );
        assert_eq!(
            call,
            NativeCall {
                cost: COSTS.block_hash_history_lookup,
                slot: Some(U256::from(1)),
                block_hash_height: Some(8_192),
            }
        );
        let mut host = RecordingHost {
            slot_is_warm,
            slot_loads: Vec::new(),
            block_hash_reads: Vec::new(),
        };
        let result = run_native_call(call, SLOAD_COST, gas_limit, RESERVOIR, &mut host).unwrap();
        (result, host)
    }

    fn assert_out_of_gas(result: &InterpreterResult) {
        assert_eq!(result.result, InstructionResult::PrecompileOOG);
        assert!(result.output.is_empty());
        assert_eq!(result.gas.remaining(), 0);
        assert_eq!(result.gas.reservoir(), RESERVOIR);
    }

    fn assert_returns_hash(result: &InterpreterResult, remaining: u64) {
        assert_eq!(result.result, InstructionResult::Return);
        assert_eq!(result.output.as_ref(), HASH.as_slice());
        assert_eq!(result.gas.remaining(), remaining);
        assert_eq!(result.gas.reservoir(), RESERVOIR);
    }

    #[test]
    fn storage_is_read_only_after_its_cost_is_charged() {
        let warm = COSTS.block_hash_history_lookup + SLOAD_COST.warm;
        let cold = warm + SLOAD_COST.cold_surcharge;
        let slot = U256::from(1);

        // Without the warm price, nothing is read.
        let (result, host) = lookup(true, warm - 1);
        assert_out_of_gas(&result);
        assert!(host.slot_loads.is_empty());
        assert!(host.block_hash_reads.is_empty());

        // Without the cold surcharge, a cold slot is not loaded, but a warm one is.
        let (result, host) = lookup(false, cold - 1);
        assert_out_of_gas(&result);
        assert_eq!(host.slot_loads, [(slot, true)]);
        assert!(host.block_hash_reads.is_empty());

        let (result, host) = lookup(true, warm + 5);
        assert_returns_hash(&result, 5);
        assert_eq!(host.slot_loads, [(slot, true)]);
        assert_eq!(host.block_hash_reads, [8_192]);

        let (result, host) = lookup(false, cold + 5);
        assert_returns_hash(&result, 5);
        assert_eq!(host.slot_loads, [(slot, false)]);
        assert_eq!(host.block_hash_reads, [8_192]);
    }

    #[test]
    fn rejected_requests_read_nothing() {
        let call = block_hash_history_call(&COSTS, &[0; HASH_LENGTH - 1], U256::from(2));
        let mut host = RecordingHost {
            slot_is_warm: false,
            slot_loads: Vec::new(),
            block_hash_reads: Vec::new(),
        };
        let result = run_native_call(call, SLOAD_COST, 1_000, RESERVOIR, &mut host).unwrap();
        assert_eq!(result.result, InstructionResult::Revert);
        assert_eq!(
            result.gas.remaining(),
            1_000 - COSTS.block_hash_history_invalid_input
        );
        assert!(host.slot_loads.is_empty());
        assert!(host.block_hash_reads.is_empty());
    }

    #[test]
    fn beacon_roots_requests_read_the_timestamp_slot_and_revert() {
        let timestamp = 8_191 * 3 + 5;
        let call = beacon_roots_call(&COSTS, &U256::from(timestamp).to_be_bytes::<32>());
        assert_eq!(
            call,
            NativeCall {
                cost: COSTS.beacon_roots_unknown_timestamp,
                slot: Some(U256::from(5)),
                block_hash_height: None,
            }
        );
        assert_eq!(
            beacon_roots_call(&COSTS, &[0; HASH_LENGTH]),
            NativeCall::revert(COSTS.beacon_roots_zero_timestamp)
        );
    }
}
