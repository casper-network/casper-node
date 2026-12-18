//! Which account records EVM execution writes to global state.
//!
//! revm returns every account it loaded, including addresses that execution
//! only read or warmed. Only accounts that execution changed may be written.
use std::collections::BTreeSet;

use casper_types::{account::AccountHash, execution::TransformKindV2};

use super::*;

const DEPLOYER: evm::Address = evm::Address::new([1; 20]);
const ABSENT: evm::Address = evm::Address::new([0xab; 20]);
const ECRECOVER: evm::Address =
    evm::Address::new([0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1]);

/// Records the executor keeps for an EVM address backed by its deterministic purse.
fn evm_native_record_keys(address: evm::Address) -> [Key; 4] {
    [
        Key::Evm(EvmAddr::Account(address)),
        Key::Evm(EvmAddr::Nonce(address)),
        Key::Evm(EvmAddr::CodeHash(address)),
        Key::Balance(evm::deterministic_purse(address).addr()),
    ]
}

/// Records the executor may write for an EVM address linked to a Casper account.
fn linked_record_keys(address: evm::Address, main_purse: URef) -> [Key; 4] {
    [
        Key::Evm(EvmAddr::Account(address)),
        Key::Evm(EvmAddr::Nonce(address)),
        Key::Evm(EvmAddr::CodeHash(address)),
        Key::Balance(main_purse.addr()),
    ]
}

/// Number of transforms recorded so far, to diff against after execution.
fn effects_len<R>(tracking_copy: &TrackingCopy<R>) -> usize
where
    R: StateReader<Key, StoredValue, Error = GlobalStateError>,
{
    tracking_copy.effects().len()
}

/// Keys written, pruned or added to after the first `since` transforms.
/// Reads record `Identity` transforms, which change nothing and are skipped.
fn keys_transformed_since<R>(tracking_copy: &TrackingCopy<R>, since: usize) -> BTreeSet<Key>
where
    R: StateReader<Key, StoredValue, Error = GlobalStateError>,
{
    tracking_copy.effects().transforms()[since..]
        .iter()
        .filter(|transform| !matches!(transform.kind(), TransformKindV2::Identity))
        .map(|transform| *transform.key())
        .collect()
}

/// Which of `keys` were written, pruned or added to after the first `since`
/// transforms.
fn transformed<R>(tracking_copy: &TrackingCopy<R>, since: usize, keys: &[Key]) -> Vec<Key>
where
    R: StateReader<Key, StoredValue, Error = GlobalStateError>,
{
    let transformed = keys_transformed_since(tracking_copy, since);
    keys.iter()
        .copied()
        .filter(|key| transformed.contains(key))
        .collect()
}

/// Records for `address` that execution after the first `since` transforms
/// wrote, pruned or left in place.
fn account_records<R>(
    tracking_copy: &mut TrackingCopy<R>,
    since: usize,
    address: evm::Address,
) -> Vec<Key>
where
    R: StateReader<Key, StoredValue, Error = GlobalStateError>,
{
    let keys = evm_native_record_keys(address);
    let mut found = transformed(tracking_copy, since, &keys);
    for key in keys {
        let exists = tracking_copy
            .read(&key)
            .expect("record read should not fail")
            .is_some();
        if exists && !found.contains(&key) {
            found.push(key);
        }
    }
    found
}

/// Collects a failure when `keys` is not empty.
fn expect_none(failures: &mut Vec<String>, what: &str, keys: Vec<Key>) {
    if !keys.is_empty() {
        failures.push(format!("{what}: {keys:?}"));
    }
}

fn assert_no_failures(failures: Vec<String>) {
    assert!(failures.is_empty(), "{failures:#?}");
}

fn push_address(runtime: &mut Vec<u8>, address: evm::Address) {
    runtime.push(opcode::PUSH20);
    runtime.extend_from_slice(address.as_bytes());
}

/// Appends a call with empty calldata whose result is discarded. STATICCALL
/// and DELEGATECALL take no value, so `value_wei` must be zero for them.
fn append_call(runtime: &mut Vec<u8>, call_opcode: u8, target: evm::Address, value_wei: u64) {
    runtime.extend([
        opcode::PUSH1,
        0, // return size
        opcode::PUSH1,
        0, // return offset
        opcode::PUSH1,
        0, // calldata size
        opcode::PUSH1,
        0, // calldata offset
    ]);
    if call_opcode == opcode::CALL {
        runtime.push(opcode::PUSH8);
        runtime.extend_from_slice(&value_wei.to_be_bytes());
    } else {
        assert!(matches!(
            call_opcode,
            opcode::STATICCALL | opcode::DELEGATECALL
        ));
        assert_eq!(value_wei, 0);
    }
    push_address(runtime, target);
    runtime.extend([opcode::GAS, call_opcode, opcode::POP]);
}

/// Appends an access to `target` that loads the account without changing it.
/// STATICCALL, like a zero-value CALL, also marks its target touched.
fn append_read(runtime: &mut Vec<u8>, read_opcode: u8, target: evm::Address) {
    match read_opcode {
        opcode::BALANCE | opcode::EXTCODESIZE | opcode::EXTCODEHASH => {
            push_address(runtime, target);
            runtime.extend([read_opcode, opcode::POP]);
        }
        opcode::EXTCODECOPY => {
            // size, code offset, memory offset
            runtime.extend([opcode::PUSH1, 32, opcode::PUSH1, 0, opcode::PUSH1, 0]);
            push_address(runtime, target);
            runtime.push(opcode::EXTCODECOPY);
        }
        opcode::STATICCALL | opcode::DELEGATECALL => {
            append_call(runtime, read_opcode, target, 0);
        }
        other => panic!("unsupported read opcode {other:#x}"),
    }
}

/// A signed EIP-1559 call from the test signer, funded so it validates.
fn funded_signed_call<R>(
    tracking_copy: &mut TrackingCopy<R>,
    to: evm::Address,
    access_list: AccessList,
) -> EvmTransaction
where
    R: StateReader<Key, StoredValue, Error = GlobalStateError>,
{
    let transaction = eip1559_transaction_with_access_list(to, Vec::new(), access_list, 0);
    seed_evm_balance(
        tracking_copy,
        transaction.from(),
        U512::from(1_000_000_000u64),
    );
    transaction
}

#[test]
fn unused_access_list_entries_do_not_write_account_records() {
    let executor = executor(EvmSpec::Osaka);
    let (mut tracking_copy, data_access_layer, _tempdir) = tracking_copy();
    let target = deploy_code(
        &executor,
        &data_access_layer,
        &mut tracking_copy,
        DEPLOYER,
        init_code_returning(vec![opcode::STOP]),
    );
    let existing = evm::Address::new([0xb1; 20]);
    seed_evm_balance(&mut tracking_copy, existing, U512::from(5u64));
    let transaction = funded_signed_call(
        &mut tracking_copy,
        target,
        AccessList(
            [ABSENT, existing]
                .into_iter()
                .map(|address| AccessListItem {
                    address: to_alloy_address(address),
                    storage_keys: vec![B256::from([3u8; 32])],
                })
                .collect(),
        ),
    );
    let since = effects_len(&tracking_copy);

    let outcome = execute_transaction(
        &executor,
        &data_access_layer,
        &mut tracking_copy,
        transaction,
    );

    assert_eq!(outcome.status, ExecutionStatus::Success);
    assert_eq!(outcome.gas_used, 21_000 + 2 * (2_400 + 1_900));
    let mut failures = Vec::new();
    expect_none(
        &mut failures,
        "absent access-list entry",
        account_records(&mut tracking_copy, since, ABSENT),
    );
    expect_none(
        &mut failures,
        "existing access-list entry",
        transformed(&tracking_copy, since, &evm_native_record_keys(existing)),
    );
    assert_no_failures(failures);
}

#[test]
fn reading_an_absent_account_does_not_create_it() {
    let mut failures = Vec::new();
    for read_opcode in [
        opcode::BALANCE,
        opcode::EXTCODESIZE,
        opcode::EXTCODEHASH,
        opcode::EXTCODECOPY,
        opcode::DELEGATECALL,
    ] {
        let executor = executor(EvmSpec::Osaka);
        let (mut tracking_copy, data_access_layer, _tempdir) = tracking_copy();
        let mut runtime = Vec::new();
        append_read(&mut runtime, read_opcode, ABSENT);
        runtime.push(opcode::STOP);
        let probe = deploy_code(
            &executor,
            &data_access_layer,
            &mut tracking_copy,
            DEPLOYER,
            init_code_returning(runtime),
        );
        let since = effects_len(&tracking_copy);

        execute_call(
            &executor,
            &data_access_layer,
            &mut tracking_copy,
            DEPLOYER,
            Some(probe),
            Vec::new(),
        );

        expect_none(
            &mut failures,
            &format!("opcode {read_opcode:#x}"),
            account_records(&mut tracking_copy, since, ABSENT),
        );
    }
    assert_no_failures(failures);
}

#[test]
fn reverted_call_into_an_absent_account_does_not_create_it() {
    let mut failures = Vec::new();
    for value_wei in [0, 1, DEFAULT_WEI_PER_MOTE] {
        let executor = executor(EvmSpec::Osaka);
        let (mut tracking_copy, data_access_layer, _tempdir) = tracking_copy();
        let mut runtime = Vec::new();
        append_call(&mut runtime, opcode::CALL, ABSENT, value_wei);
        runtime.extend(reverting_runtime());
        let probe = deploy_code(
            &executor,
            &data_access_layer,
            &mut tracking_copy,
            DEPLOYER,
            init_code_returning(runtime),
        );
        write_existing_evm_balance(&mut tracking_copy, probe, U512::one());
        let transaction = funded_signed_call(&mut tracking_copy, probe, AccessList::default());
        let sender = transaction.from();
        let since = effects_len(&tracking_copy);

        let outcome = execute_transaction(
            &executor,
            &data_access_layer,
            &mut tracking_copy,
            transaction,
        );

        let what = format!("{value_wei} wei");
        assert_eq!(outcome.status, ExecutionStatus::Revert, "{what}");
        assert_eq!(
            outcome.supply_reduction_motes().unwrap(),
            U512::zero(),
            "{what}"
        );
        expect_none(
            &mut failures,
            &format!("{what}: absent callee"),
            account_records(&mut tracking_copy, since, ABSENT),
        );
        // The revert undoes everything the transaction's call frame did,
        // including touching the probe.
        expect_none(
            &mut failures,
            &format!("{what}: reverted probe"),
            transformed(&tracking_copy, since, &evm_native_record_keys(probe)),
        );
        assert_eq!(read_balance(&mut tracking_copy, probe), U512::one());
        // The sender's nonce bump happens before the call frame and survives.
        assert!(
            keys_transformed_since(&tracking_copy, since)
                .contains(&Key::Evm(EvmAddr::Nonce(sender))),
            "{what}: sender nonce was not written"
        );
        assert_eq!(read_evm_nonce(&mut tracking_copy, sender), 1, "{what}");
    }
    assert_no_failures(failures);
}

#[test]
fn read_only_access_does_not_rewrite_existing_accounts() {
    let executor = executor(EvmSpec::Osaka);
    let (mut tracking_copy, data_access_layer, _tempdir) = tracking_copy();
    let callee = deploy_code(
        &executor,
        &data_access_layer,
        &mut tracking_copy,
        DEPLOYER,
        return_word_contract_init_code(42),
    );
    let holder = evm::Address::new([0xb1; 20]);
    seed_evm_balance(&mut tracking_copy, holder, U512::from(5u64));
    // A Casper-linked address with no nonce or code-hash records yet.
    let linked = evm::Address::new([0xb2; 20]);
    let linked_hash = AccountHash::new([0xb2; 32]);
    let linked_purse = URef::new([0xb3; 32], AccessRights::READ_ADD_WRITE);
    seed_account(
        &mut tracking_copy,
        linked_hash,
        linked_purse,
        U512::from(7u64),
    );
    tracking_copy.write(
        Key::Evm(EvmAddr::Account(linked)),
        StoredValue::CLValue(CLValue::from_t(Key::Account(linked_hash)).unwrap()),
    );

    // Zero-value calls mark their target touched without changing it.
    let mut runtime = Vec::new();
    for target in [callee, holder, linked] {
        append_call(&mut runtime, opcode::CALL, target, 0);
    }
    append_read(&mut runtime, opcode::STATICCALL, callee);
    append_read(&mut runtime, opcode::EXTCODEHASH, callee);
    append_read(&mut runtime, opcode::BALANCE, holder);
    append_read(&mut runtime, opcode::BALANCE, linked);
    runtime.push(opcode::STOP);
    let probe = deploy_code(
        &executor,
        &data_access_layer,
        &mut tracking_copy,
        DEPLOYER,
        init_code_returning(runtime),
    );
    let transaction = funded_signed_call(&mut tracking_copy, probe, AccessList::default());
    let sender = transaction.from();
    let since = effects_len(&tracking_copy);

    let outcome = execute_transaction(
        &executor,
        &data_access_layer,
        &mut tracking_copy,
        transaction,
    );

    assert_eq!(outcome.status, ExecutionStatus::Success);
    assert_eq!(outcome.supply_reduction_motes().unwrap(), U512::zero());
    let mut failures = Vec::new();
    for (what, keys) in [
        ("transaction target", evm_native_record_keys(probe)),
        ("called contract", evm_native_record_keys(callee)),
        ("called EVM-native account", evm_native_record_keys(holder)),
        (
            "called linked account",
            linked_record_keys(linked, linked_purse),
        ),
    ] {
        expect_none(
            &mut failures,
            what,
            transformed(&tracking_copy, since, &keys),
        );
    }
    assert_no_failures(failures);
    assert_eq!(read_evm_nonce(&mut tracking_copy, probe), 1);
    assert_eq!(read_balance(&mut tracking_copy, holder), U512::from(5u64));
    assert_eq!(read_balance(&mut tracking_copy, linked), U512::from(7u64));
    for key in [
        Key::Evm(EvmAddr::Nonce(linked)),
        Key::Evm(EvmAddr::CodeHash(linked)),
    ] {
        assert_eq!(tracking_copy.read(&key).unwrap(), None, "{key} exists");
    }
    // The sender did change, so its nonce is still written.
    assert!(
        keys_transformed_since(&tracking_copy, since).contains(&Key::Evm(EvmAddr::Nonce(sender)))
    );
    assert_eq!(read_evm_nonce(&mut tracking_copy, sender), 1);
}

#[test]
fn eip7702_authorization_of_absent_authority_persists_when_call_reverts() {
    let executor = executor(EvmSpec::Osaka);
    let authority = authorization_authority();
    let (mut tracking_copy, data_access_layer, _tempdir) = tracking_copy();
    let delegate = deploy_code(
        &executor,
        &data_access_layer,
        &mut tracking_copy,
        DEPLOYER,
        reverting_contract_init_code(),
    );
    let (transaction, _) = eip7702_transaction(authority, delegate, 0, 0, Vec::new());
    let sender = transaction.from();
    seed_evm_balance(&mut tracking_copy, sender, U512::from(1_000_000_000u64));
    assert_eq!(read_evm_identity(&mut tracking_copy, authority), None);
    let since = effects_len(&tracking_copy);

    let outcome = execute_transaction(
        &executor,
        &data_access_layer,
        &mut tracking_copy,
        transaction,
    );

    assert_eq!(outcome.status, ExecutionStatus::Revert);
    // Authorization is applied before the call frame, so the revert keeps it.
    assert_eq!(
        read_evm_identity(&mut tracking_copy, authority),
        Some(Key::URef(evm::deterministic_purse(authority)))
    );
    assert_eq!(read_evm_nonce(&mut tracking_copy, authority), 1);
    let code_hash = read_code_hash(&mut tracking_copy, authority);
    assert_eq!(
        read_code(&mut tracking_copy, code_hash),
        Some(delegation_code(delegate))
    );
    assert_eq!(read_evm_nonce(&mut tracking_copy, sender), 1);
    // The delegate's code ran in the authority's context; its own account
    // was only read.
    let mut failures = Vec::new();
    expect_none(
        &mut failures,
        "delegate",
        transformed(&tracking_copy, since, &evm_native_record_keys(delegate)),
    );
    assert_no_failures(failures);
}

#[test]
fn balance_losses_ignore_accounts_execution_only_read() {
    // (value sent, expected supply reduction, recipient's final motes)
    for (value_wei, reduction_motes, recipient_motes) in
        [(1, 1u64, 0u64), (DEFAULT_WEI_PER_MOTE, 0, 1)]
    {
        let executor = executor(EvmSpec::Osaka);
        let (mut tracking_copy, data_access_layer, _tempdir) = tracking_copy();
        let recipient = evm::Address::new([0xc1; 20]);
        let mut runtime = Vec::new();
        append_read(&mut runtime, opcode::BALANCE, ABSENT);
        append_read(&mut runtime, opcode::EXTCODESIZE, ABSENT);
        append_call(&mut runtime, opcode::CALL, recipient, value_wei);
        runtime.push(opcode::STOP);
        let probe = deploy_code(
            &executor,
            &data_access_layer,
            &mut tracking_copy,
            DEPLOYER,
            init_code_returning(runtime),
        );
        write_existing_evm_balance(&mut tracking_copy, probe, U512::from(2u64));
        let since = effects_len(&tracking_copy);

        let outcome = execute_call(
            &executor,
            &data_access_layer,
            &mut tracking_copy,
            DEPLOYER,
            Some(probe),
            Vec::new(),
        );

        let what = format!("{value_wei} wei");
        assert_eq!(
            outcome.supply_reduction_motes().unwrap(),
            U512::from(reduction_motes),
            "{what}"
        );
        assert_eq!(
            read_balance(&mut tracking_copy, probe),
            U512::one(),
            "{what}"
        );
        assert_eq!(
            read_balance(&mut tracking_copy, recipient),
            U512::from(recipient_motes),
            "{what}"
        );
        let mut failures = Vec::new();
        expect_none(
            &mut failures,
            &format!("{what}: absent read target"),
            account_records(&mut tracking_copy, since, ABSENT),
        );
        assert_no_failures(failures);
    }
}

/// Pins the behaviour for accounts that a zero-value CALL or a STATICCALL
/// touches but leaves empty (nonce 0, no code, zero balance). They are written
/// as records, and existing empty records are kept. Casper does not follow
/// EIP-161 here, which would delete touched empty accounts.
#[test]
fn zero_value_calls_persist_touched_empty_accounts() {
    for (call_opcode, target) in [
        (opcode::CALL, ABSENT),
        (opcode::CALL, ECRECOVER),
        (opcode::STATICCALL, ABSENT),
    ] {
        let executor = executor(EvmSpec::Osaka);
        let (mut tracking_copy, data_access_layer, _tempdir) = tracking_copy();
        let mut runtime = Vec::new();
        append_call(&mut runtime, call_opcode, target, 0);
        runtime.push(opcode::STOP);
        let probe = deploy_code(
            &executor,
            &data_access_layer,
            &mut tracking_copy,
            DEPLOYER,
            init_code_returning(runtime),
        );

        for round in ["absent", "existing empty"] {
            let what = format!("opcode {call_opcode:#x} to {target:?}, {round}");
            let since = effects_len(&tracking_copy);

            execute_call(
                &executor,
                &data_access_layer,
                &mut tracking_copy,
                DEPLOYER,
                Some(probe),
                Vec::new(),
            );

            let transformed = keys_transformed_since(&tracking_copy, since);
            for key in evm_native_record_keys(target) {
                assert!(transformed.contains(&key), "{what}: {key} not written");
            }
            assert_eq!(
                read_evm_identity(&mut tracking_copy, target),
                Some(Key::URef(evm::deterministic_purse(target))),
                "{what}"
            );
            assert_eq!(read_evm_nonce(&mut tracking_copy, target), 0, "{what}");
            assert_eq!(
                read_code_hash(&mut tracking_copy, target),
                EMPTY_CODE_HASH,
                "{what}"
            );
            assert_eq!(
                read_balance(&mut tracking_copy, target),
                U512::zero(),
                "{what}"
            );
        }
    }

    // A zero-value transaction to an absent address does the same.
    let executor = executor(EvmSpec::Osaka);
    let (mut tracking_copy, data_access_layer, _tempdir) = tracking_copy();
    let transaction = legacy_transaction_to(Some(7), to_alloy_address(ABSENT), U256::ZERO, 21_000);
    seed_evm_balance(&mut tracking_copy, transaction.from(), U512::one());
    let since = effects_len(&tracking_copy);

    let outcome = execute_transaction(
        &executor,
        &data_access_layer,
        &mut tracking_copy,
        transaction,
    );

    assert_eq!(outcome.status, ExecutionStatus::Success);
    let transformed = keys_transformed_since(&tracking_copy, since);
    for key in evm_native_record_keys(ABSENT) {
        assert!(transformed.contains(&key), "transaction: {key} not written");
    }
}
