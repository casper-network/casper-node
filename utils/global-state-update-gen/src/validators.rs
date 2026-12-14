use casper_engine_test_support::LmdbWasmTestBuilder;
use casper_execution_engine::engine_state::engine_config::DEFAULT_PROTOCOL_VERSION;
use casper_types::{AsymmetricType, PublicKey, U512};
use clap::ArgMatches;

use crate::{
    generic::{
        config::{AccountConfig, Config, ValidatorConfig},
        update_from_config,
    },
    utils::{hash_from_str, protocol_version_from_matches},
};

pub(crate) fn generate_validators_update(matches: &ArgMatches) {
    let data_dir = matches
        .get_one::<String>("data_dir")
        .map(String::as_str)
        .unwrap_or(".");
    let state_hash = hash_from_str(
        matches
            .get_one::<String>("hash")
            .map(String::as_str)
            .unwrap(),
    );
    let accounts = match matches.get_many::<String>("validator") {
        None => vec![],
        Some(values) => values
            .map(|validator_def| {
                let mut fields = validator_def.split(',').map(str::to_owned);

                let public_key_str = fields
                    .next()
                    .expect("validator config should contain a public key");
                let public_key = PublicKey::from_hex(public_key_str.as_bytes())
                    .expect("validator config should have a valid public key");

                let stake_str = fields
                    .next()
                    .expect("validator config should contain a stake");
                let stake =
                    U512::from_dec_str(&stake_str).expect("stake should be a valid decimal number");

                let maybe_new_balance_str = fields.next();
                let maybe_new_balance = maybe_new_balance_str.as_ref().map(|balance_str| {
                    U512::from_dec_str(balance_str)
                        .expect("balance should be a valid decimal number")
                });

                AccountConfig {
                    public_key,
                    balance: maybe_new_balance,
                    validator: Some(ValidatorConfig {
                        bonded_amount: stake,
                        delegation_rate: None,
                        delegators: None,
                        reservations: None,
                    }),
                }
            })
            .collect(),
    };
    let protocol_version = protocol_version_from_matches(matches);

    let config = Config {
        accounts,
        transfers: vec![],
        only_listed_validators: true,
        slash_instead_of_unbonding: false,
        protocol_version,
    };

    let builder = LmdbWasmTestBuilder::open_raw(
        data_dir,
        Default::default(),
        DEFAULT_PROTOCOL_VERSION,
        state_hash,
    );
    update_from_config(builder, config);
}
