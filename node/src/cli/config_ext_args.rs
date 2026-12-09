//! Normalization of the `-C`/`--config-ext` command-line arguments.
//!
//! clap's multi-valued options can't express the rules below, so the overrides are rewritten into
//! the unambiguous `--config-ext=<ENTRY>` form before the command line is parsed:
//!
//! * `-C VALUE...`, `-CVALUE...` and `--config-ext VALUE...` take values until the next argument
//!   starting with `-` (other than `-` itself), or until a separate value containing `;` has been
//!   taken. A `-C` without any value is ignored.
//! * `-C=VALUE` and `--config-ext=VALUE` take exactly one value.
//! * Every value is split on `;`, and empty entries are dropped.
//! * Arguments after `--` are left untouched.
//!
//! Only the `standard` subcommand (alias `validator`) has the option, so the arguments of other
//! subcommands are left untouched as well.

use std::ffi::OsString;

const SHORT: &str = "-C";
const LONG: &str = "--config-ext";
const DELIMITER: char = ';';

/// Splits a value of `-C` or of the `NODE_CONFIG` environment variable into its entries.
pub(crate) fn split_entries(value: &str) -> impl Iterator<Item = &str> {
    value.split(DELIMITER).filter(|entry| !entry.is_empty())
}

/// Rewrites all `-C`/`--config-ext` values given to the `standard` subcommand as
/// `--config-ext=<ENTRY>` arguments with one entry each.
pub(crate) fn normalize<I>(args: I) -> Vec<OsString>
where
    I: IntoIterator<Item = OsString>,
{
    let mut args = args.into_iter();
    // The binary name, followed by the subcommand.
    let mut normalized: Vec<OsString> = args.by_ref().take(2).collect();
    if !matches!(
        normalized.get(1).and_then(|subcommand| subcommand.to_str()),
        Some("standard" | "validator")
    ) {
        normalized.extend(args);
        return normalized;
    }

    let mut args = args.peekable();
    while let Some(arg) = args.next() {
        let Some(text) = arg.to_str() else {
            normalized.push(arg);
            continue;
        };
        if text == "--" {
            normalized.push(arg);
            normalized.extend(args);
            break;
        }
        if let Some(value) = text
            .strip_prefix("-C=")
            .or_else(|| text.strip_prefix("--config-ext="))
        {
            push_entries(&mut normalized, value);
            continue;
        }
        let attached_value = if text == SHORT || text == LONG {
            None
        } else if let Some(value) = text.strip_prefix(SHORT) {
            Some(value.to_owned())
        } else {
            normalized.push(arg);
            continue;
        };

        // A `;` in an attached value doesn't end the list of values; only one in a separate value does.
        let mut values: Vec<String> = attached_value.into_iter().collect();
        let mut done = false;
        while !done {
            match args.peek().and_then(|next| next.to_str()) {
                Some(next) if !is_new_arg(next) => {
                    done = next.contains(DELIMITER);
                    values.push(next.to_owned());
                    let _ = args.next();
                }
                _ => break,
            }
        }
        for value in &values {
            push_entries(&mut normalized, value);
        }
    }
    normalized
}

/// Whether the argument starts a new flag or option rather than being a value.
fn is_new_arg(arg: &str) -> bool {
    arg.starts_with('-') && arg != "-"
}

fn push_entries(normalized: &mut Vec<OsString>, value: &str) {
    normalized.extend(split_entries(value).map(|entry| OsString::from(format!("{LONG}={entry}"))));
}
