mod admins;
mod balances;
mod decode;
mod generic;
mod system_entity_registry;
mod utils;
mod validators;

use admins::generate_admins;
use clap::{crate_version, Arg, ArgAction, Command};

use crate::{
    balances::generate_balances_update, decode::decode_file, generic::generate_generic_update,
    system_entity_registry::generate_system_entity_registry,
    validators::generate_validators_update,
};

fn main() {
    let matches = Command::new("Global State Update Generator")
        .version(crate_version!())
        .about("Generates a global state update file based on the supplied parameters")
        .subcommand(
            Command::new("change-validators")
                .about("Generates an update changing the validators set")
                .arg(
                    Arg::new("data_dir")
                        .short('d')
                        .long("data-dir")
                        .value_name("PATH")
                        .help("Data storage directory containing the global state database file")
                        .required(true),
                )
                .arg(
                    Arg::new("hash")
                        .short('s')
                        .long("state-hash")
                        .value_name("HEX_STRING")
                        .help("The global state hash to be used as the base")
                        .required(true),
                )
                .arg(
                    Arg::new("validator")
                        .short('v')
                        .long("validator")
                        .value_name("KEY,STAKE[,BALANCE]")
                        .help("A validator config in the format 'public_key,stake[,balance]'")
                        .required(true)
                        .action(ArgAction::Append),
                ),
        )
        .subcommand(
            Command::new("balances")
                .about("Generates an update changing account balances")
                .arg(
                    Arg::new("data_dir")
                        .short('d')
                        .long("data-dir")
                        .value_name("PATH")
                        .help("Data storage directory containing the global state database file")
                        .required(true),
                )
                .arg(
                    Arg::new("hash")
                        .short('s')
                        .long("state-hash")
                        .value_name("HEX_STRING")
                        .help("The global state hash to be used as the base")
                        .required(true),
                )
                .arg(
                    Arg::new("from")
                        .short('f')
                        .long("from")
                        .value_name("ACCOUNT_HASH")
                        .help("Source account hash (with the account-hash- prefix)")
                        .required(true),
                )
                .arg(
                    Arg::new("to")
                        .short('t')
                        .long("to")
                        .value_name("ACCOUNT_HASH")
                        .help("Target account hash (with the account-hash- prefix)")
                        .required(true),
                )
                .arg(
                    Arg::new("amount")
                        .short('a')
                        .long("amount")
                        .value_name("MOTES")
                        .help("Amount to be transferred")
                        .required(true),
                ),
        )
        .subcommand(
            Command::new("migrate-into-system-contract-registry")
                .about("Generates an update creating the system entity registry")
                .arg(
                    Arg::new("data_dir")
                        .short('d')
                        .long("data-dir")
                        .value_name("PATH")
                        .help("Data storage directory containing the global state database file")
                        .required(true),
                )
                .arg(
                    Arg::new("hash")
                        .short('s')
                        .long("state-hash")
                        .value_name("HEX_STRING")
                        .help("The global state hash to be used as the base")
                        .required(false),
                ),
        )
        .subcommand(
            Command::new("generic")
                .about("Generates a generic update based on a config file")
                .arg(
                    Arg::new("data_dir")
                        .short('d')
                        .long("data-dir")
                        .value_name("PATH")
                        .help("Data storage directory containing the global state database file")
                        .required(true),
                )
                .arg(
                    Arg::new("hash")
                        .short('s')
                        .long("state-hash")
                        .value_name("HEX_STRING")
                        .help("The global state hash to be used as the base")
                        .required(true),
                )
                .arg(
                    Arg::new("config_file")
                        .value_name("FILE")
                        .index(1)
                        .required(true)
                        .help("The config file to be used for generating the update"),
                ),
        )
        .subcommand(
            Command::new("generate-admins")
                .about("Generates entries to create new admin accounts on a private chain")
                .arg(
                    Arg::new("data_dir")
                        .short('d')
                        .long("data-dir")
                        .value_name("PATH")
                        .help("Data storage directory containing the global state database file")
                        .required(true),
                )
                .arg(
                    Arg::new("hash")
                        .short('s')
                        .long("state-hash")
                        .value_name("HEX_STRING")
                        .help("The global state hash to be used as the base")
                        .required(true),
                )
                .arg(
                    Arg::new("admin")
                        .short('a')
                        .long("admin")
                        .value_name("PUBLIC_KEY,BALANCE")
                        .help("A new admin account")
                        .required(true)
                        .action(ArgAction::Append),
                ),
        )
        .subcommand(
            Command::new("decode")
                .about("Decodes the global_state.toml file into a readable form")
                .arg(
                    Arg::new("file")
                        .value_name("FILE")
                        .index(1)
                        .required(true)
                        .help("The file to be decoded"),
                ),
        )
        .get_matches();

    match matches.subcommand() {
        Some(("change-validators", sub_matches)) => generate_validators_update(sub_matches),
        Some(("balances", sub_matches)) => generate_balances_update(sub_matches),
        Some(("migrate-into-system-contract-registry", sub_matches)) => {
            generate_system_entity_registry(sub_matches)
        }
        Some(("generic", sub_matches)) => generate_generic_update(sub_matches),
        Some(("generate-admins", sub_matches)) => generate_admins(sub_matches),
        Some(("decode", sub_matches)) => decode_file(sub_matches),
        other => {
            let subcommand = other.map_or("", |(name, _)| name);
            println!("Unknown subcommand: \"{}\"", subcommand);
        }
    }
}
