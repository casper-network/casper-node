//! Command-line option parsing.
//!
//! Most configuration is done via config files (see [`config`](../config/index.html) for details).

pub mod arglang;
mod config_ext_args;

use std::{
    alloc::System,
    env,
    ffi::{OsStr, OsString},
    fs,
    path::{Path, PathBuf},
    str::FromStr,
    sync::Arc,
};

use anyhow::{self, bail, Context};
use clap::{error::ErrorKind, CommandFactory, Parser};
use prometheus::Registry;
use regex::Regex;
use stats_alloc::{StatsAlloc, INSTRUMENTED_SYSTEM};
use toml::{value::Table, Value};
use tracing::{error, info};

use casper_types::{Chainspec, ChainspecRawBytes};

use crate::{
    components::network::Identity as NetworkIdentity,
    logging,
    reactor::{main_reactor, Runner},
    setup_signal_hooks,
    types::ExitCode,
    utils::{
        chain_specification::validate_chainspec, config_specification::validate_config,
        evm_preinstalls::load_preinstall_bytecodes, Loadable, WithDir,
    },
};

// We override the standard allocator to gather metrics and tune the allocator via the MALLOC_CONF
// env var.
#[global_allocator]
static ALLOC: &StatsAlloc<System> = &INSTRUMENTED_SYSTEM;

/// Environment variable holding configuration overrides, separated by `;`.
const CONFIG_EXT_ENV_VAR: &str = "NODE_CONFIG";

// Note: The docstring on `Cli` is the help shown when calling the binary with `--help`.
#[derive(Debug, Parser)]
#[command(version = crate::VERSION_STRING_COLOR.as_str())]
#[allow(rustdoc::invalid_html_tags)]
/// Casper blockchain node.
pub enum Cli {
    /// Run the node in standard mode.
    ///
    /// Loads the configuration values from the given configuration file or uses defaults if not
    /// given, then runs the reactor.
    #[command(alias = "validator")]
    Standard {
        /// Path to configuration file.
        config: PathBuf,

        // `Cli::parse_args` normalizes these arguments and appends the overrides from the
        // environment, so clap's `env` support isn't used here.
        #[arg(short = 'C', long, value_delimiter = ';')]
        /// Overrides and extensions for configuration file entries in the form
        /// <SECTION>.<KEY>=<VALUE>.  For example, '-C=node.chainspec_config_path=chainspec.toml'
        ///
        /// Overrides can also be given in the NODE_CONFIG environment variable, separated by ';'.
        /// They are applied after the ones given on the command line.
        config_ext: Vec<ConfigExt>,
    },
    /// Migrate modified values from the old config as required after an upgrade.
    MigrateConfig {
        /// Path to configuration file of previous version of node.
        #[arg(long)]
        old_config: PathBuf,
        /// Path to configuration file of this version of node.
        #[arg(long)]
        new_config: PathBuf,
    },
    /// Migrate any stored data as required after an upgrade.
    MigrateData {
        /// Path to configuration file of previous version of node.
        #[arg(long)]
        old_config: PathBuf,
        /// Path to configuration file of this version of node.
        #[arg(long)]
        new_config: PathBuf,
    },
    /// Verify that a given config file can be parsed.
    ValidateConfig {
        /// Path to configuration file.
        config: PathBuf,
    },
}

#[derive(Clone, Debug)]
/// Command line extension to be applied to TOML-based config file values.
pub struct ConfigExt {
    section: String,
    key: String,
    value: String,
}

impl ConfigExt {
    /// Updates TOML table with updated or extended key value pairs.
    ///
    /// Returns errors if the respective sections to be updated are not TOML tables or if parsing
    /// the command line options failed.
    fn update_toml_table(&self, toml_value: &mut Value) -> anyhow::Result<()> {
        let table = toml_value
            .as_table_mut()
            .ok_or_else(|| anyhow::anyhow!("configuration table is not a table"))?;

        if !table.contains_key(&self.section) {
            table.insert(self.section.clone(), Value::Table(Table::new()));
        }
        let val = arglang::parse(&self.value)?;
        table[&self.section]
            .as_table_mut()
            .ok_or_else(|| {
                anyhow::anyhow!("configuration section {} is not a table", self.section)
            })?
            .insert(self.key.clone(), val);
        Ok(())
    }
}

impl FromStr for ConfigExt {
    type Err = anyhow::Error;

    /// Attempts to create a ConfigExt from a str patterned as `section.key=value`
    fn from_str(input: &str) -> Result<Self, Self::Err> {
        let re = Regex::new(r"^([^.]+)\.([^=]+)=(.+)$").unwrap();
        let captures = re
            .captures(input)
            .context("could not parse config_ext (see README.md)")?;
        Ok(ConfigExt {
            section: captures
                .get(1)
                .context("failed to find section")?
                .as_str()
                .to_owned(),
            key: captures
                .get(2)
                .context("failed to find key")?
                .as_str()
                .to_owned(),
            value: captures
                .get(3)
                .context("failed to find value")?
                .as_str()
                .to_owned(),
        })
    }
}

/// Appends the overrides from the `NODE_CONFIG` environment variable, if set, after the ones given
/// on the command line.
fn append_env_config_ext(
    config_ext: &mut Vec<ConfigExt>,
    env_value: Option<&OsStr>,
) -> anyhow::Result<()> {
    let Some(env_value) = env_value else {
        return Ok(());
    };
    let env_value = env_value
        .to_str()
        .with_context(|| format!("{} is not valid UTF-8", CONFIG_EXT_ENV_VAR))?;
    for entry in config_ext_args::split_entries(env_value) {
        let item = entry
            .parse()
            .with_context(|| format!("invalid entry '{}' in {}", entry, CONFIG_EXT_ENV_VAR))?;
        config_ext.push(item);
    }
    Ok(())
}

impl Cli {
    /// Parses the command line and the `NODE_CONFIG` environment variable, exiting on errors.
    ///
    /// Use this rather than `Cli::parse`: it applies the `-C` rules described in `config_ext_args`,
    /// and appends the overrides from `NODE_CONFIG` after those from the command line.
    pub fn parse_args() -> Self {
        Self::try_parse_args(env::args_os(), env::var_os(CONFIG_EXT_ENV_VAR))
            .unwrap_or_else(|error| error.exit())
    }

    fn try_parse_args<I>(args: I, env_config_ext: Option<OsString>) -> Result<Self, clap::Error>
    where
        I: IntoIterator<Item = OsString>,
    {
        let mut cli = Self::try_parse_from(config_ext_args::normalize(args))?;
        if let Cli::Standard { config_ext, .. } = &mut cli {
            append_env_config_ext(config_ext, env_config_ext.as_deref()).map_err(|error| {
                Self::command().error(ErrorKind::ValueValidation, format!("{:#}", error))
            })?;
        }
        Ok(cli)
    }

    /// Executes selected CLI command.
    pub async fn run(self) -> anyhow::Result<i32> {
        match self {
            Cli::Standard { config, config_ext } => {
                // Setup UNIX signal hooks.
                setup_signal_hooks();

                let mut reactor_config = Self::init(&config, config_ext)?;

                // We use a `ChaCha20Rng` for the production node. For one, we want to completely
                // eliminate any chance of runtime failures, regardless of how small (these
                // exist with `OsRng`). Additionally, we want to limit the number of syscalls for
                // performance reasons.
                let mut rng = crate::new_rng();

                let registry = Registry::new();

                let (chainspec, chainspec_raw_bytes) =
                    <(Chainspec, ChainspecRawBytes)>::from_path(reactor_config.dir())?;

                info!(
                    protocol_version = %chainspec.protocol_version(),
                    build_version = %crate::VERSION_STRING.as_str(),
                    "node starting up"
                );

                if !validate_chainspec(&chainspec) {
                    bail!("invalid chainspec");
                }

                load_preinstall_bytecodes(
                    reactor_config.dir(),
                    chainspec.evm_config.enabled,
                    &chainspec.evm_config.preinstalls,
                )?;

                if !validate_config(reactor_config.value()) {
                    bail!("invalid config");
                }

                reactor_config.value_mut().ensure_valid(&chainspec);

                let network_identity = NetworkIdentity::from_config(WithDir::new(
                    reactor_config.dir(),
                    reactor_config.value().network.clone(),
                ))
                .context("failed to create a network identity")?;

                let mut main_runner = Runner::<main_reactor::MainReactor>::with_metrics(
                    reactor_config,
                    Arc::new(chainspec),
                    Arc::new(chainspec_raw_bytes),
                    network_identity,
                    &mut rng,
                    &registry,
                )
                .await?;

                let exit_code = main_runner.run(&mut rng).await;
                Ok(exit_code as i32)
            }
            Cli::MigrateConfig {
                old_config,
                new_config,
            } => {
                let new_config = Self::init(&new_config, vec![])?;

                let old_root = old_config
                    .parent()
                    .map_or_else(|| "/".into(), Path::to_path_buf);
                let encoded_old_config = fs::read_to_string(&old_config)
                    .context("could not read old configuration file")
                    .with_context(|| old_config.display().to_string())?;
                let old_config = toml::from_str(&encoded_old_config)?;

                info!(build_version = %crate::VERSION_STRING.as_str(), "migrating config");
                crate::config_migration::migrate_config(
                    WithDir::new(old_root, old_config),
                    new_config,
                )?;
                Ok(ExitCode::Success as i32)
            }
            Cli::MigrateData {
                old_config,
                new_config,
            } => {
                let new_config = Self::init(&new_config, vec![])?;

                let old_root = old_config
                    .parent()
                    .map_or_else(|| "/".into(), Path::to_path_buf);
                let encoded_old_config = fs::read_to_string(&old_config)
                    .context("could not read old configuration file")
                    .with_context(|| old_config.display().to_string())?;
                let old_config = toml::from_str(&encoded_old_config)?;

                info!(build_version = %crate::VERSION_STRING.as_str(), "migrating data");
                crate::data_migration::migrate_data(
                    WithDir::new(old_root, old_config),
                    new_config,
                )?;
                Ok(ExitCode::Success as i32)
            }
            Cli::ValidateConfig { config } => {
                info!(build_version = %crate::VERSION_STRING.as_str(), config_file = ?config, "validating config file");
                match Self::init(&config, vec![]) {
                    Ok(reactor_config) if !validate_config(reactor_config.value()) => {
                        error!(build_version = %crate::VERSION_STRING.as_str(), config_file = ?config, "config file is not valid");
                        bail!("invalid config")
                    }
                    Ok(_config) => {
                        info!(build_version = %crate::VERSION_STRING.as_str(), config_file = ?config, "config file is valid");
                        Ok(ExitCode::Success as i32)
                    }
                    Err(err) => {
                        // initialize manually in case of error to avoid double initialization
                        logging::init_with_config(&Default::default())?;
                        error!(build_version = %crate::VERSION_STRING.as_str(), config_file = ?config, "config file is not valid");
                        Err(err)
                    }
                }
            }
        }
    }

    /// Parses the config file for the current version of casper-node, and initializes logging.
    fn init(
        config: &Path,
        config_ext: Vec<ConfigExt>,
    ) -> anyhow::Result<WithDir<main_reactor::Config>> {
        // Determine the parent directory of the configuration file, if any.
        // Otherwise, we default to `/`.
        let root = config
            .parent()
            .map_or_else(|| "/".into(), Path::to_path_buf);

        // The app supports running without a config file, using default values.
        let encoded_config = fs::read_to_string(config)
            .context("could not read configuration file")
            .with_context(|| config.display().to_string())?;

        // Get the TOML table version of the config indicated from CLI args, or from a new
        // defaulted config instance if one is not provided.
        let mut config_table: Value = toml::from_str(&encoded_config)?;

        // If any command line overrides to the config values are passed, apply them.
        for item in config_ext {
            item.update_toml_table(&mut config_table)?;
        }

        // Create main config, including any overridden values.
        let main_config: main_reactor::Config = config_table.try_into()?;
        logging::init_with_config(&main_config.logging)?;

        Ok(WithDir::new(root, main_config))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(args: &[&str], env_config_ext: Option<&str>) -> Result<Cli, clap::Error> {
        Cli::try_parse_args(
            args.iter().map(OsString::from),
            env_config_ext.map(OsString::from),
        )
    }

    /// Returns the config path and the overrides as `section.key=value` strings.
    fn parse_standard(args: &[&str], env_config_ext: Option<&str>) -> (PathBuf, Vec<String>) {
        match parse(args, env_config_ext).expect("should parse") {
            Cli::Standard { config, config_ext } => (
                config,
                config_ext
                    .iter()
                    .map(|ext| format!("{}.{}={}", ext.section, ext.key, ext.value))
                    .collect(),
            ),
            other => panic!("expected standard mode, got {:?}", other),
        }
    }

    #[test]
    fn cli_definition_is_valid() {
        Cli::command().debug_assert();
    }

    #[test]
    fn should_parse_config_overrides() {
        let (config, overrides) = parse_standard(
            &[
                "casper-node",
                "validator",
                "config.toml",
                "-C",
                "a.b=1;c.d=x",
                "--config-ext=e.f=[1, 2]",
            ],
            None,
        );
        assert_eq!(config, PathBuf::from("config.toml"));
        assert_eq!(overrides, ["a.b=1", "c.d=x", "e.f=[1, 2]"]);
    }

    #[test]
    fn should_take_multiple_values_per_option() {
        let cases: &[(&[&str], &[&str])] = &[
            (
                &["config.toml", "-C", "a.b=1", "c.d=2"],
                &["a.b=1", "c.d=2"],
            ),
            (&["-C", "a.b=1;c.d=2", "config.toml"], &["a.b=1", "c.d=2"]),
            (
                &["-C", "a.b=1", "c.d=2;e.f=3", "config.toml"],
                &["a.b=1", "c.d=2", "e.f=3"],
            ),
            (&["-C", "a.b=1;", "config.toml"], &["a.b=1"]),
            (&["-C=a.b=1", "config.toml"], &["a.b=1"]),
            (&["--config-ext=a.b=1", "config.toml"], &["a.b=1"]),
            (
                &["-C", "a.b=1", "-C", "c.d=2", "--", "config.toml"],
                &["a.b=1", "c.d=2"],
            ),
            (&["config.toml", "-Ca.b=1;", "c.d=2"], &["a.b=1", "c.d=2"]),
            (&["config.toml", "-C"], &[]),
        ];
        for (args, expected) in cases {
            let args: Vec<_> = ["casper-node", "validator"]
                .iter()
                .chain(*args)
                .copied()
                .collect();
            let (config, overrides) = parse_standard(&args, None);
            assert_eq!(config, PathBuf::from("config.toml"), "{:?}", args);
            assert_eq!(overrides, *expected, "{:?}", args);
        }
    }

    #[test]
    fn should_reject_invalid_overrides() {
        // The option consumes the config path, so it is missing.
        assert!(parse(
            &["casper-node", "validator", "-C", "a.b=1", "config.toml"],
            None
        )
        .is_err());
        // Only one value can follow the `=` form.
        assert!(parse(
            &[
                "casper-node",
                "validator",
                "config.toml",
                "-C=a.b=1",
                "c.d=2"
            ],
            None
        )
        .is_err());
        assert!(parse(
            &["casper-node", "validator", "config.toml", "-C", "bad"],
            None
        )
        .is_err());
    }

    #[test]
    fn should_apply_environment_overrides_after_command_line_ones() {
        let args = ["casper-node", "validator", "config.toml", "-C", "a.b=1"];
        let (_, overrides) = parse_standard(&args, Some("x.y=9;a.b=7"));
        assert_eq!(overrides, ["a.b=1", "x.y=9", "a.b=7"]);

        let (_, overrides) = parse_standard(&args[..3], Some("x.y=9;"));
        assert_eq!(overrides, ["x.y=9"]);

        let (_, overrides) = parse_standard(&args, Some(""));
        assert_eq!(overrides, ["a.b=1"]);

        assert!(parse(&args, Some("bad")).is_err());
    }

    #[test]
    fn should_not_touch_other_subcommands() {
        let args: Vec<OsString> = ["casper-node", "validate-config", "-C", "a.b=1;c.d=2"]
            .iter()
            .map(OsString::from)
            .collect();
        assert_eq!(config_ext_args::normalize(args.clone()), args);

        // `NODE_CONFIG` only applies to the standard subcommand.
        let cli = parse(
            &["casper-node", "validate-config", "config.toml"],
            Some("bad"),
        )
        .expect("should parse");
        assert!(
            matches!(cli, Cli::ValidateConfig { config } if config == Path::new("config.toml"))
        );
    }

    #[test]
    fn should_parse_migration_subcommands() {
        let cli = Cli::try_parse_from([
            "casper-node",
            "migrate-config",
            "--old-config",
            "old.toml",
            "--new-config",
            "new.toml",
        ])
        .expect("should parse");
        assert!(matches!(
            cli,
            Cli::MigrateConfig { old_config, new_config }
                if old_config == Path::new("old.toml") && new_config == Path::new("new.toml")
        ));

        assert!(Cli::try_parse_from(["casper-node", "migrate-data", "--old-config", "a"]).is_err());
    }
}
