use casper_engine_test_support::{
    ExecuteRequestBuilder, LmdbWasmTestBuilder, DEFAULT_ACCOUNT_ADDR, DEFAULT_PROPOSER_ADDR,
    LOCAL_GENESIS_REQUEST,
};
use casper_execution_engine::{
    engine_state::{EngineConfigBuilder, Error},
    execution::ExecError,
};
use casper_types::{
    api_error::ApiError,
    runtime_args,
    system::mint::{self, ARG_AMOUNT},
    U512,
};

const CONTRACT: &str = "regression_20260923.wasm";
const ARG_MODE: &str = "mode";
const ARG_TARGET: &str = "target";
const ARG_TRANSFER_AMOUNT: &str = "transfer_amount";
const APPROVED_SPENDING_LIMIT: u64 = 1_000_000_000;
const TRANSFER_COUNT: u64 = 2;

fn recipient_balance(builder: &LmdbWasmTestBuilder) -> U512 {
    let recipient = builder
        .get_entity_with_named_keys_by_account_hash(*DEFAULT_PROPOSER_ADDR)
        .expect("recipient account should exist");
    builder.get_purse_balance(recipient.main_purse())
}

fn setup() -> LmdbWasmTestBuilder {
    let mut builder = LmdbWasmTestBuilder::default();
    let mut genesis_request = LOCAL_GENESIS_REQUEST.clone();
    genesis_request.set_enable_entity(false);
    builder.run_genesis(genesis_request);
    // The contract installs a stored-session (`EntryPointType::Caller`) entry point, which only
    // the legacy contract path accepts; new entity installs reject stored session logic.
    builder.with_engine_config(EngineConfigBuilder::new().with_enable_entity(false).build());

    let install_request = ExecuteRequestBuilder::standard(
        *DEFAULT_ACCOUNT_ADDR,
        CONTRACT,
        runtime_args! {
            ARG_AMOUNT => U512::zero(),
            ARG_MODE => "install",
        },
    )
    .build();
    builder.exec(install_request).expect_success().commit();

    builder
}

fn assert_excess_spending_is_rejected(mode: &str) {
    let mut builder = setup();
    let balance_before = recipient_balance(&builder);

    let request = ExecuteRequestBuilder::standard(
        *DEFAULT_ACCOUNT_ADDR,
        CONTRACT,
        runtime_args! {
            ARG_AMOUNT => U512::from(APPROVED_SPENDING_LIMIT),
            ARG_MODE => mode,
            ARG_TARGET => *DEFAULT_PROPOSER_ADDR,
            ARG_TRANSFER_AMOUNT => U512::from(APPROVED_SPENDING_LIMIT),
        },
    )
    .build();
    builder.exec(request).commit();

    let error = builder.get_error();
    let moved = recipient_balance(&builder) - balance_before;
    assert!(
        matches!(
            &error,
            Some(Error::Exec(ExecError::Revert(ApiError::Mint(code))))
                if *code == mint::Error::UnapprovedSpendingAmount as u8
        ),
        "{mode} bypassed the approved spending limit: limit {APPROVED_SPENDING_LIMIT}, \
         attempted {} transfers, moved {moved}, error {error:?}",
        TRANSFER_COUNT,
    );
    assert_eq!(
        moved,
        U512::zero(),
        "a rejected transaction must not transfer motes",
    );
}

#[ignore]
#[test]
fn regression_20260923_direct_transfer_control() {
    assert_excess_spending_is_rejected("direct");
}

#[ignore]
#[test]
fn regression_20260923_call_contract_ret_must_preserve_spending_limit() {
    assert_excess_spending_is_rejected("call_contract");
}

#[ignore]
#[test]
fn regression_20260923_call_versioned_contract_ret_must_preserve_spending_limit() {
    assert_excess_spending_is_rejected("call_versioned_contract");
}

#[ignore]
#[test]
fn regression_20260923_call_package_version_ret_must_preserve_spending_limit() {
    assert_excess_spending_is_rejected("call_package_version");
}
