//! Gas charged by direct calls to the natively served EIP-2935 and EIP-4788 predeploys.
//!
//! Casper's precompile provider serves `CALL` and `STATICCALL` into these predeploys natively.
//! `DELEGATECALL` and `CALLCODE` run the installed bytecode instead. Both routes must charge the
//! same gas for the same request: the bytecode's cost, with its one `SLOAD` priced warm or cold
//! as EIP-2929 prices any `SLOAD`.
use super::*;

/// Gas budget large enough for every request in this module.
const AMPLE_BUDGET: u64 = 100_000;

fn probe_address() -> evm::Address {
    evm::Address::new([0x55; 20])
}

fn empty_address() -> evm::Address {
    evm::Address::new([0x77; 20])
}

/// Probe runtime: forwards `calldata[64..]` to the address in `calldata[32..64]` with
/// `call_opcode` and a gas budget of `calldata[..32]`. With `warm_up`, it first makes the same
/// call, unmeasured and with all available gas.
///
/// Returns the first returned word, the gas consumed around the call, and the success flag.
/// Memory is expanded before the measurement so the call itself expands nothing.
fn probe_runtime(call_opcode: u8, warm_up: bool) -> Vec<u8> {
    let mut code = vec![
        opcode::PUSH0,
        opcode::PUSH2,
        0x02,
        0x00,
        opcode::MSTORE, // touch memory[..0x220]
        opcode::PUSH1,
        64,
        opcode::CALLDATASIZE,
        opcode::SUB, // [len]
        opcode::DUP1,
        opcode::PUSH1,
        64,
        opcode::PUSH0,
        opcode::CALLDATACOPY, // memory[..len] = calldata[64..]
    ];
    if warm_up {
        code.extend([
            opcode::PUSH1,
            32, // return size
            opcode::PUSH2,
            0x01,
            0x80,          // return offset
            opcode::DUP3,  // argument size
            opcode::PUSH0, // argument offset
            opcode::PUSH1,
            32,
            opcode::CALLDATALOAD, // target
            opcode::GAS,
            call_opcode,
            opcode::POP, // [len]
        ]);
    }
    code.extend([
        opcode::GAS, // [len, gas_before]
        opcode::PUSH1,
        32, // return size
        opcode::PUSH2,
        0x01,
        0x80,          // return offset
        opcode::DUP4,  // argument size
        opcode::PUSH0, // argument offset
        opcode::PUSH1,
        32,
        opcode::CALLDATALOAD, // target
        opcode::PUSH0,
        opcode::CALLDATALOAD, // gas budget
        call_opcode,          // [len, gas_before, success]
        opcode::GAS,          // [len, gas_before, success, gas_after]
        opcode::SWAP1,
        opcode::PUSH2,
        0x01,
        0xc0,
        opcode::MSTORE, // memory[0x1c0] = success
        opcode::SWAP1,
        opcode::SUB,
        opcode::PUSH2,
        0x01,
        0xa0,
        opcode::MSTORE, // memory[0x1a0] = gas_before - gas_after
        opcode::PUSH1,
        96,
        opcode::PUSH2,
        0x01,
        0x80,
        opcode::RETURN,
    ]);
    code
}

struct Probed {
    output: Vec<u8>,
    gas: u64,
    success: bool,
}

#[allow(clippy::too_many_arguments)]
fn probe(
    executor: &EvmExecutor,
    data_access_layer: &DataAccessLayer<LmdbGlobalState>,
    state: &TrackingCopy<LmdbGlobalStateView>,
    call_opcode: u8,
    warm_up: bool,
    target: evm::Address,
    budget: u64,
    block_number: u64,
    input: &[u8],
) -> Probed {
    let mut view = state.fork();
    seed_evm_code(
        &mut view,
        probe_address(),
        probe_runtime(call_opcode, warm_up),
    );
    let calldata = [&word(budget)[..], &address_word(target)[..], input].concat();
    let mut request = call_request(
        evm::Address::ZERO,
        Some(probe_address()),
        calldata,
        CasperU256::zero(),
    );
    request.block.number = block_number;
    let outcome = executor
        .execute(data_access_layer, &mut view, request)
        .expect("probe should execute");
    assert_eq!(outcome.status, ExecutionStatus::Success);
    Probed {
        output: outcome.output[..32].to_vec(),
        gas: decode_word(&outcome.output[32..64]),
        success: decode_word(&outcome.output[64..]) == 1,
    }
}

/// State with both predeploys installed and a block header stored at height 1.
fn system_contract_state() -> (
    TrackingCopy<LmdbGlobalStateView>,
    DataAccessLayer<LmdbGlobalState>,
    impl Send,
) {
    let (mut state, data_access_layer, tempdir) = tracking_copy();
    seed_evm_code(
        &mut state,
        eip2935::BLOCK_HASH_HISTORY_ADDRESS,
        eip2935::BLOCK_HASH_HISTORY_CODE.to_vec(),
    );
    seed_evm_code(
        &mut state,
        eip4788::BEACON_ROOTS_ADDRESS,
        eip4788::BEACON_ROOTS_CODE.to_vec(),
    );
    write_block_header(&data_access_layer, &block_header(1));
    (state, data_access_layer, tempdir)
}

struct Case {
    name: &'static str,
    block_number: u64,
    input: Vec<u8>,
    cost: u64,
    /// The native result, or `None` for a revert.
    output: Option<Vec<u8>>,
}

fn block_hash_case(
    name: &'static str,
    block_number: u64,
    input: &[u8],
    cost: u64,
    output: Option<Vec<u8>>,
) -> Case {
    Case {
        name,
        block_number,
        input: input.to_vec(),
        cost,
        output,
    }
}

fn beacon_roots_case(name: &'static str, input: &[u8], cost: u64) -> Case {
    Case {
        name,
        block_number: 2,
        input: input.to_vec(),
        cost,
        output: None,
    }
}

/// Checks that the native route and the installed bytecode charge `case.cost` and burn the
/// whole budget when given one gas less. With `warm_up`, each measured call follows the same
/// call in the same transaction.
fn assert_charges(target: evm::Address, warm_up: bool, cases: &[Case]) {
    let executor = executor(EvmSpec::Osaka);
    let (state, data_access_layer, _tempdir) = system_contract_state();
    // DELEGATECALL runs the installed bytecode; STATICCALL is served natively.
    for (route, call_opcode) in [
        ("bytecode DELEGATECALL", opcode::DELEGATECALL),
        ("native STATICCALL", opcode::STATICCALL),
    ] {
        let measure = |target, budget, block_number, input: &[u8]| {
            probe(
                &executor,
                &data_access_layer,
                &state,
                call_opcode,
                warm_up,
                target,
                budget,
                block_number,
                input,
            )
        };
        // A codeless account costs only the call itself.
        let overhead = measure(empty_address(), AMPLE_BUDGET, 2, &[]).gas;
        for case in cases {
            let name = case.name;
            let ample = measure(target, AMPLE_BUDGET, case.block_number, &case.input);
            assert_eq!(ample.gas - overhead, case.cost, "{route}, {name}: gas");
            assert_eq!(
                ample.success,
                case.output.is_some(),
                "{route}, {name}: success"
            );
            if call_opcode == opcode::STATICCALL {
                let expected = case.output.clone().unwrap_or(vec![0; 32]);
                assert_eq!(ample.output, expected, "{route}, {name}: output");
            }

            let short = measure(target, case.cost - 1, case.block_number, &case.input);
            assert!(!short.success, "{route}, {name}: must run out of gas");
            assert_eq!(
                short.gas - overhead,
                case.cost - 1,
                "{route}, {name}: out of gas burns the budget"
            );
        }
    }
}

#[test]
fn eip2935_direct_calls_charge_the_installed_bytecode_cost() {
    let window = eip2935::HISTORY_BUFFER_LENGTH;
    let stored_hash = block_header(1).block_hash().as_ref().to_vec();
    let mut above_u64 = [0xff; evm::HASH_LENGTH];
    above_u64[0] = 1;
    // Dispatch and length check 42, revert tail 5, window checks 32 and 27, then
    // PUSH2 3 + SWAP1 3 + MOD 5 + cold SLOAD 2,100 + PUSH0 2 + MSTORE 6 + PUSH1 3 + PUSH0 2.
    let case = block_hash_case;
    assert_charges(
        eip2935::BLOCK_HASH_HISTORY_ADDRESS,
        false,
        &[
            case(
                "stored header",
                2,
                &word(1),
                2_225,
                Some(stored_hash.clone()),
            ),
            case("missing header", 2, &word(0), 2_225, Some(vec![0; 32])),
            case(
                "oldest height",
                window + 1,
                &word(1),
                2_225,
                Some(stored_hash),
            ),
            case("empty input", 2, &[], 47, None),
            case("short input", 2, &[0; 31], 47, None),
            case("long input", 2, &[0; 33], 47, None),
            case("current height", 2, &word(2), 79, None),
            case("future height", 2, &word(3), 79, None),
            case("height above u64", 2, &above_u64, 79, None),
            case("expired height", window + 2, &word(1), 106, None),
        ],
    );
}

#[test]
fn eip4788_direct_calls_revert_at_the_installed_bytecode_cost() {
    // Casper never writes the ring buffer, so the bytecode reverts for every request:
    // dispatch and length check 42, then revert 4; or the zero-timestamp check 25 and revert 5;
    // or the zero-timestamp check 25, the slot computation and timestamp comparison 33 with one
    // cold SLOAD 2,100, and revert 4.
    let case = beacon_roots_case;
    assert_charges(
        eip4788::BEACON_ROOTS_ADDRESS,
        false,
        &[
            case("empty input", &[], 46),
            case("short input", &[0; 31], 46),
            case("long input", &[0; 33], 46),
            case("zero timestamp", &word(0), 72),
            case("block timestamp", &word(block().timestamp), 2_204),
            case("largest timestamp", &[0xff; 32], 2_204),
        ],
    );
}

#[test]
fn eip2935_repeat_lookups_charge_the_warm_sload_price() {
    let window = eip2935::HISTORY_BUFFER_LENGTH;
    let stored_hash = block_header(1).block_hash().as_ref().to_vec();
    // The earlier lookup of the same height warmed the slot the lookup reads, so its SLOAD
    // costs 100 instead of 2,100: 125 + 100. Rejected requests read no slot.
    let case = block_hash_case;
    assert_charges(
        eip2935::BLOCK_HASH_HISTORY_ADDRESS,
        true,
        &[
            case("stored header", 2, &word(1), 225, Some(stored_hash.clone())),
            case("missing header", 2, &word(0), 225, Some(vec![0; 32])),
            case(
                "oldest height",
                window + 1,
                &word(1),
                225,
                Some(stored_hash),
            ),
            case("short input", 2, &[0; 31], 47, None),
            case("current height", 2, &word(2), 79, None),
            case("expired height", window + 2, &word(1), 106, None),
        ],
    );
}

#[test]
fn eip4788_repeat_calls_stay_cold_because_they_revert() {
    // Every call reverts, and the revert undoes the warm access its SLOAD recorded, so the
    // next call reads a cold slot again.
    let case = beacon_roots_case;
    assert_charges(
        eip4788::BEACON_ROOTS_ADDRESS,
        true,
        &[
            case("short input", &[0; 31], 46),
            case("zero timestamp", &word(0), 72),
            case("block timestamp", &word(block().timestamp), 2_204),
        ],
    );
}

/// Executes a signed EIP-2930 call at block 2 whose access list names `listed_slot` of
/// `target`, and returns the status, the output and the gas used beyond the intrinsic gas.
fn access_listed_call(
    target: evm::Address,
    input: AbiWord,
    listed_slot: u64,
) -> (ExecutionStatus, Vec<u8>, u64) {
    let executor = executor(EvmSpec::Osaka);
    let (state, data_access_layer, _tempdir) = system_contract_state();
    let tx = TxEip2930 {
        chain_id: 7,
        nonce: 0,
        gas_price: 1,
        gas_limit: 1_000_000,
        to: TxKind::Call(to_alloy_address(target)),
        value: U256::ZERO,
        input: input.to_vec().into(),
        access_list: AccessList(vec![AccessListItem {
            address: to_alloy_address(target),
            storage_keys: vec![B256::from(word(listed_slot))],
        }]),
    };
    let signature = secp256k1::sign_message(B256::from(SIGNING_SECRET), tx.signature_hash())
        .expect("transaction signing should succeed");
    let envelope: TxEnvelope = tx.into_signed(signature).into();
    let transaction = EvmTransaction::from_signed_rlp(
        envelope.encoded_2718(),
        Timestamp::zero(),
        casper_types::TimeDiff::from_seconds(60),
    )
    .expect("transaction should decode");

    let mut view = state.fork();
    seed_evm_balance(&mut view, transaction.from(), U512::from(1_000_000_000u64));
    let mut request_block = block();
    request_block.number = 2;
    let outcome = executor
        .execute(
            &data_access_layer,
            &mut view,
            ExecuteRequest {
                block: request_block,
                kind: ExecuteKind::Transaction(Box::new(transaction)),
            },
        )
        .expect("transaction should execute");
    // 21,000 base gas, the calldata, and the 2,400 per-address and 1,900 per-storage-key
    // access-list prepayments.
    let intrinsic = 21_000 + input_gas(&input) + 2_400 + 1_900;
    (outcome.status, outcome.output, outcome.gas_used - intrinsic)
}

#[test]
fn access_listed_slots_charge_the_warm_sload_price() {
    let stored_hash = block_header(1).block_hash().as_ref().to_vec();
    let address = eip2935::BLOCK_HASH_HISTORY_ADDRESS;
    // A lookup of height 1 reads slot 1.
    assert_eq!(
        access_listed_call(address, word(1), 1),
        (ExecutionStatus::Success, stored_hash.clone(), 225)
    );
    assert_eq!(
        access_listed_call(address, word(1), 2),
        (ExecutionStatus::Success, stored_hash, 2_225)
    );

    // A call for a timestamp reads slot `timestamp % 8191`.
    let window = eip4788::HISTORY_BUFFER_LENGTH;
    let timestamp = block().timestamp;
    let address = eip4788::BEACON_ROOTS_ADDRESS;
    assert_eq!(
        access_listed_call(address, word(timestamp), timestamp % window),
        (ExecutionStatus::Revert, Vec::new(), 204)
    );
    assert_eq!(
        access_listed_call(address, word(timestamp), timestamp % window + 1),
        (ExecutionStatus::Revert, Vec::new(), 2_204)
    );
}

/// Top-level calls report the halt reason that inner calls cannot observe.
fn assert_top_level_out_of_gas(
    target: evm::Address,
    input: Vec<u8>,
    cost: u64,
    status: ExecutionStatus,
    output: Vec<u8>,
) {
    let executor = executor(EvmSpec::Osaka);
    let (state, data_access_layer, _tempdir) = system_contract_state();
    let intrinsic = 21_000 + input_gas(&input);
    let mut request = call_request(evm::Address::ZERO, Some(target), input, CasperU256::zero());
    request.block.number = 2;

    set_gas(&mut request, intrinsic + cost);
    let covered = executor
        .execute(&data_access_layer, &mut state.fork(), request.clone())
        .unwrap();
    assert_eq!(covered.status, status);
    assert_eq!(covered.output, output);
    assert_eq!(covered.gas_used, intrinsic + cost);

    set_gas(&mut request, intrinsic + cost - 1);
    let uncovered = executor
        .execute(&data_access_layer, &mut state.fork(), request)
        .unwrap();
    assert_eq!(
        uncovered.status,
        ExecutionStatus::Halt(evm::HaltReason::OutOfGas(evm::OutOfGasError::Precompile))
    );
    assert!(uncovered.output.is_empty());
    assert_eq!(uncovered.gas_used, intrinsic + cost - 1);
}

#[test]
fn eip2935_lookup_without_enough_gas_halts_out_of_gas() {
    assert_top_level_out_of_gas(
        eip2935::BLOCK_HASH_HISTORY_ADDRESS,
        word(1).to_vec(),
        2_225,
        ExecutionStatus::Success,
        block_header(1).block_hash().as_ref().to_vec(),
    );
}

#[test]
fn eip4788_call_without_enough_gas_halts_out_of_gas() {
    assert_top_level_out_of_gas(
        eip4788::BEACON_ROOTS_ADDRESS,
        word(block().timestamp).to_vec(),
        2_204,
        ExecutionStatus::Revert,
        Vec::new(),
    );
}
