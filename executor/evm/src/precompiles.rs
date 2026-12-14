//! Casper EVM precompile provider.

use std::collections::BTreeMap;

use casper_storage::{
    eip2935::{BLOCK_HASH_HISTORY_ADDRESS, HISTORY_BUFFER_LENGTH},
    eip4788::BEACON_ROOTS_ADDRESS,
    global_state::{error::Error as GlobalStateError, state::StateReader},
};
use casper_types::{evm::HASH_LENGTH, EvmSystemContractCosts, Key, StoredValue};
use revm::{
    context_interface::{Block as _, Cfg, ContextError, ContextTr},
    handler::{EthPrecompiles, PrecompileProvider},
    interpreter::{CallInputs, CallScheme, Gas, InstructionResult, InterpreterResult},
    primitives::{hardfork::SpecId, Address, AddressSet, Bytes, B256, U256},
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
    cost: u64,
    /// Height of the block hash to return. `None` reverts.
    block_hash_height: Option<u64>,
}

impl NativeCall {
    fn revert(cost: u64) -> Self {
        Self {
            cost,
            block_hash_height: None,
        }
    }
}

/// Classifies an EIP-4788 request.
///
/// Casper does not support Ethereum beacon-chain roots and records none, so every request
/// reverts. That is EIP-4788's answer for a timestamp without a stored root, and it is what the
/// installed bytecode returns when run against Casper state. Each request is charged what that
/// bytecode charges.
fn beacon_roots_call(costs: &EvmSystemContractCosts, input: &[u8]) -> NativeCall {
    let cost = if input.len() != HASH_LENGTH {
        costs.beacon_roots_invalid_input
    } else if input.iter().all(|byte| *byte == 0) {
        costs.beacon_roots_zero_timestamp
    } else {
        costs.beacon_roots_unknown_timestamp
    };
    NativeCall::revert(cost)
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
    if block_number - height > U256::from(HISTORY_BUFFER_LENGTH) {
        return NativeCall::revert(costs.block_hash_history_expired_block);
    }
    // Block numbers fit in u64, so a height below the current block does too.
    let Ok(height) = u64::try_from(height) else {
        return NativeCall::revert(costs.block_hash_history_lookup);
    };
    NativeCall {
        cost: costs.block_hash_history_lookup,
        block_hash_height: Some(height),
    }
}

/// Charges `call.cost`, then reads its block hash, if any.
///
/// A call that cannot pay halts out of gas before any read, as revm's own precompiles do:
/// `PrecompileOOG` consumes the frame's regular gas.
fn run_native_call(
    call: NativeCall,
    gas_limit: u64,
    reservoir: u64,
    read_block_hash: impl FnOnce(u64) -> Result<B256, DbError>,
) -> Result<InterpreterResult, DbError> {
    // Native calls use only regular gas. Keep the frame's reservoir so that EIP-8037
    // accounting is unchanged.
    let mut gas = Gas::new_with_regular_gas_and_reservoir(gas_limit, reservoir);
    if !gas.record_regular_cost(call.cost) {
        gas.spend_all();
        return Ok(InterpreterResult::new(
            InstructionResult::PrecompileOOG,
            Bytes::new(),
            gas,
        ));
    }
    let Some(height) = call.block_hash_height else {
        return Ok(InterpreterResult::new(
            InstructionResult::Revert,
            Bytes::new(),
            gas,
        ));
    };
    let hash = read_block_hash(height)?;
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
        let result = run_native_call(call, inputs.gas_limit, inputs.reservoir, |height| {
            context.db_mut().block_hash_at_height(height)
        })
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

    #[test]
    fn block_hash_is_read_only_after_its_cost_is_charged() {
        let lookup = || block_hash_history_call(&COSTS, &[0; HASH_LENGTH], U256::from(2));
        assert_eq!(
            lookup(),
            NativeCall {
                cost: COSTS.block_hash_history_lookup,
                block_hash_height: Some(0),
            }
        );

        let reservoir = 7;
        let short = run_native_call(lookup(), lookup().cost - 1, reservoir, |_| {
            panic!("the block hash must not be read before its cost is charged")
        })
        .unwrap();
        assert_eq!(short.result, InstructionResult::PrecompileOOG);
        assert!(short.output.is_empty());
        assert_eq!(short.gas.remaining(), 0);
        assert_eq!(short.gas.reservoir(), reservoir);

        let hash = B256::repeat_byte(0x11);
        let paid = run_native_call(lookup(), lookup().cost + 5, reservoir, |height| {
            assert_eq!(height, 0);
            Ok(hash)
        })
        .unwrap();
        assert_eq!(paid.result, InstructionResult::Return);
        assert_eq!(paid.output.as_ref(), hash.as_slice());
        assert_eq!(paid.gas.remaining(), 5);
        assert_eq!(paid.gas.reservoir(), reservoir);
    }
}
