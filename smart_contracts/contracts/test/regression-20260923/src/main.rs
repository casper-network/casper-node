#![no_std]
#![no_main]

extern crate alloc;

use alloc::{string::String, vec};

use casper_contract::{
    contract_api::{runtime, storage, system},
    unwrap_or_revert::UnwrapOrRevert,
};
use casper_types::{
    account::AccountHash,
    addressable_entity::{
        EntityEntryPoint, EntryPointAccess, EntryPointType, EntryPoints, Parameter,
    },
    contracts::{ContractHash, ContractPackageHash},
    runtime_args, CLType, CLTyped, CLValue, EntryPointPayment, Key, RuntimeArgs, U512,
};

const ARG_MODE: &str = "mode";
const ARG_TARGET: &str = "target";
const ARG_TRANSFER_AMOUNT: &str = "transfer_amount";
const CONTRACT_HASH_KEY: &str = "regression_20260923_contract";
const CONTRACT_PACKAGE_HASH_KEY: &str = "regression_20260923_package";
const ENTRY_POINT_TRANSFER_AND_RET: &str = "transfer_and_ret";
const TRANSFER_COUNT: usize = 2;

#[no_mangle]
pub extern "C" fn transfer_and_ret() {
    let target: AccountHash = runtime::get_named_arg(ARG_TARGET);
    let transfer_amount: U512 = runtime::get_named_arg(ARG_TRANSFER_AMOUNT);

    system::transfer_to_account(target, transfer_amount, None).unwrap_or_revert();

    // `ret` is represented internally as `ExecError::Ret`. The vulnerable return path does not
    // propagate the child's reduced spending limit back into its parent context.
    runtime::ret(CLValue::from_t(()).unwrap_or_revert());
}

fn install() {
    let mut entry_points = EntryPoints::new();
    entry_points.add_entry_point(EntityEntryPoint::new(
        ENTRY_POINT_TRANSFER_AND_RET,
        vec![
            Parameter::new(ARG_TARGET, AccountHash::cl_type()),
            Parameter::new(ARG_TRANSFER_AMOUNT, U512::cl_type()),
        ],
        CLType::Unit,
        EntryPointAccess::Public,
        EntryPointType::Caller,
        EntryPointPayment::Caller,
    ));

    let (contract_hash, _version) = storage::new_contract(
        entry_points,
        None,
        Some(String::from(CONTRACT_PACKAGE_HASH_KEY)),
        None,
        None,
    );
    runtime::put_key(CONTRACT_HASH_KEY, Key::Hash(contract_hash.value()));
}

fn transfer_args() -> RuntimeArgs {
    let target: AccountHash = runtime::get_named_arg(ARG_TARGET);
    let transfer_amount: U512 = runtime::get_named_arg(ARG_TRANSFER_AMOUNT);
    runtime_args! {
        ARG_TARGET => target,
        ARG_TRANSFER_AMOUNT => transfer_amount,
    }
}

fn contract_hash() -> ContractHash {
    runtime::get_key(CONTRACT_HASH_KEY)
        .and_then(Key::into_hash_addr)
        .map(ContractHash::new)
        .unwrap_or_revert()
}

fn contract_package_hash() -> ContractPackageHash {
    runtime::get_key(CONTRACT_PACKAGE_HASH_KEY)
        .and_then(Key::into_hash_addr)
        .map(ContractPackageHash::new)
        .unwrap_or_revert()
}

fn call_contract() {
    let contract_hash = contract_hash();
    let args = transfer_args();
    for _ in 0..TRANSFER_COUNT {
        runtime::call_contract::<()>(contract_hash, ENTRY_POINT_TRANSFER_AND_RET, args.clone());
    }
}

fn call_versioned_contract() {
    let contract_package_hash = contract_package_hash();
    let args = transfer_args();
    for _ in 0..TRANSFER_COUNT {
        runtime::call_versioned_contract::<()>(
            contract_package_hash,
            None,
            ENTRY_POINT_TRANSFER_AND_RET,
            args.clone(),
        );
    }
}

fn call_package_version() {
    let contract_package_hash = contract_package_hash();
    let args = transfer_args();
    for _ in 0..TRANSFER_COUNT {
        runtime::call_package_version::<()>(
            contract_package_hash,
            None,
            None,
            ENTRY_POINT_TRANSFER_AND_RET,
            args.clone(),
        );
    }
}

fn transfer_directly() {
    let target: AccountHash = runtime::get_named_arg(ARG_TARGET);
    let transfer_amount: U512 = runtime::get_named_arg(ARG_TRANSFER_AMOUNT);
    for _ in 0..TRANSFER_COUNT {
        system::transfer_to_account(target, transfer_amount, None).unwrap_or_revert();
    }
}

#[no_mangle]
pub extern "C" fn call() {
    let mode: String = runtime::get_named_arg(ARG_MODE);
    match mode.as_str() {
        "install" => install(),
        "direct" => transfer_directly(),
        "call_contract" => call_contract(),
        "call_versioned_contract" => call_versioned_contract(),
        "call_package_version" => call_package_version(),
        _ => runtime::revert(casper_types::ApiError::InvalidArgument),
    }
}
