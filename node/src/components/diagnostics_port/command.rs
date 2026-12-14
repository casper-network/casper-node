use std::{
    fmt::{self, Display, Formatter},
    str::FromStr,
};

use clap::{Parser, Subcommand};
use serde::Serialize;
use thiserror::Error;

use super::StopAtSpec;

/// Command processing error.
///
/// Failures that occur when trying to parse an incoming client message.
#[derive(Debug, Error)]
pub(super) enum Error {
    /// Error processing a line using the shell-like lexer.
    #[error("failed to split line using shell lexing rules")]
    ShlexFailure,
    /// Not a valid command input.
    #[error(transparent)]
    Invalid(#[from] clap::Error),
}

/// Output format information is sent back to the client it.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Default)]
pub(super) enum OutputFormat {
    /// Human-readable interactive format.
    ///
    /// No string form, utilizes the `Display` implementation of types passed in.
    #[default]
    Interactive,
    /// JSON, pretty-printed.
    Json,
    /// Binary using bincode.
    Bincode,
}

impl Display for OutputFormat {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        match self {
            OutputFormat::Interactive => f.write_str("interactive"),
            OutputFormat::Json => f.write_str("json"),
            OutputFormat::Bincode => f.write_str("bincode"),
        }
    }
}

impl FromStr for OutputFormat {
    type Err = &'static str;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.to_lowercase().as_str() {
            "interactive" | "i" => Ok(OutputFormat::Interactive),
            "json" | "j" => Ok(OutputFormat::Json),
            "bincode" | "b" => Ok(OutputFormat::Bincode),
            _ => Err("invalid output format, must be one of 'interactive', 'json', 'bincode'"),
        }
    }
}

/// Action to perform.
#[derive(Debug, Subcommand)]
pub(super) enum Action {
    /// Retrieve the active diagnostics port session information.
    Session,
    /// Set options on active diagnostics port session.
    Set {
        /// Whether or not to omit command confirmation after every command sent. Defaults to off,
        /// meaning commands WILL send confirmations.
        #[arg(short, long)]
        quiet: Option<bool>,
        /// Output format for any type of response, one of `interactive`, `json` or `bincode`.
        /// Defaults to `interactive`.
        #[arg(short, long)]
        output: Option<OutputFormat>,
    },
    /// Show the current log filter configuration.
    GetLogFilter,
    /// Change the current log filter configuration.
    SetLogFilter { directive: String },
    /// Dump the state of the consensus component.
    ///
    /// It is recommended to set the output format to `bincode` if the data is to be visualized
    /// after.
    DumpConsensus {
        /// Era to dump. If omitted, dumps the latest era.
        era: Option<u64>,
    },
    /// Dump the event queues.
    DumpQueues,
    /// Get detailed networking insights.
    NetInfo,
    /// Stop the node at a certain condition.
    Stop {
        /// When to stop the node.
        ///
        /// Supports `block:12345` for block height, `era:123` for eras, `block:next` / `era:end`
        /// to stop on an upcoming block or switch block, or `now` to stop immediately. Defaults to
        /// `block:next`."
        ///
        /// Returns the previously set stopping point, if any.
        #[arg(short, long, default_value_t)]
        at: StopAtSpec,
        /// Ignore all further options to stop and clear any currently scheduled stops.
        #[arg(short, long)]
        clear: bool,
    },
    /// Activate or clear a failpoint.
    ///
    /// Failpoint syntax is as follows: `key(,meta:meta_value)*(=value)?`, with `key` being the
    /// identifier of the failpoint, `meta` being additional settings, and `value` JSON encoded.
    ///
    /// If `value` is not set, the failpoint is cleared instead of being set.
    ///
    /// The following `meta` values are understood:
    ///
    /// * `sub` sets the subkey (example: `sub:e4c2a1f`)
    /// * `p` sets the probability, must be between `0.0` and `1.0` (example: `p:0.1`)
    /// * `once` has no value and indicates the failpoint should only be fired once.
    ///
    /// No colons or commas are allowed in `key`, `meta` or `meta_value`.
    ///
    /// Examples:
    ///
    /// * `foobar` clears the failpoint with key "foobar".
    /// * `foobar,sub:example value,p:0.123,once={"hello": "world"}` sets the failpoint "foobar",
    ///   with a subkey of "example value", a probability of 12.3%, to be fired only once, and a
    ///   JSON encoded value of `{"hello": "world"}`.
    SetFailpoint {
        /// The failpoint activation/deactivation.
        activation: String,
    },
    /// Close connection server-side.
    Quit,
}

/// A command to be performed on the node's diagnostic port.
#[derive(Debug, Parser)]
pub(super) struct Command {
    #[command(subcommand)]
    pub(super) action: Action,
}

impl Command {
    /// Parses a line of input into a `Command`.
    pub(super) fn from_line(line: &str) -> Result<Self, Error> {
        let mut parts = vec!["casper-diagnostics-port".to_owned()];
        parts.extend(shlex::split(line).ok_or(Error::ShlexFailure)?);
        Ok(Self::try_parse_from(parts)?)
    }
}

#[cfg(test)]
mod tests {
    use clap::CommandFactory;

    use crate::components::diagnostics_port::{
        command::{Action, Command, OutputFormat},
        StopAtSpec,
    };

    #[test]
    fn command_definition_is_valid() {
        Command::command().debug_assert();
    }

    #[test]
    fn can_parse_simple_commands() {
        let cmd = Command::from_line("dump-consensus 123").expect("command parsing failed");
        assert!(matches!(cmd.action, Action::DumpConsensus { era } if era == Some(123)));

        let cmd = Command::from_line("dump-queues").expect("command parsing failed");
        assert!(matches!(cmd.action, Action::DumpQueues));
    }

    #[test]
    fn can_parse_commands_with_options() {
        let cmd = Command::from_line("set -q true --output json").expect("command parsing failed");
        assert!(matches!(
            cmd.action,
            Action::Set {
                quiet: Some(true),
                output: Some(OutputFormat::Json)
            }
        ));

        let cmd = Command::from_line("set").expect("command parsing failed");
        assert!(matches!(
            cmd.action,
            Action::Set {
                quiet: None,
                output: None
            }
        ));

        let cmd = Command::from_line("stop").expect("command parsing failed");
        assert!(matches!(
            cmd.action,
            Action::Stop {
                at: StopAtSpec::NextBlock,
                clear: false
            }
        ));

        let cmd = Command::from_line("stop --at block:123 -c").expect("command parsing failed");
        assert!(matches!(
            cmd.action,
            Action::Stop {
                at: StopAtSpec::BlockHeight(123),
                clear: true
            }
        ));
    }

    #[test]
    fn rejects_invalid_commands() {
        assert!(Command::from_line("no-such-command").is_err());
        assert!(Command::from_line("set -q").is_err());
        assert!(Command::from_line("set --output yaml").is_err());
        assert!(Command::from_line("stop --at sometime").is_err());
    }
}
