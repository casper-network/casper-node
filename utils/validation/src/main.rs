mod generators;

use std::{fs::File, io::BufWriter, path::PathBuf};

use anyhow::Context;
use clap::{Parser, Subcommand};

use casper_validation::{Fixture, ABI_TEST_FIXTURES};

#[derive(Parser)]
#[command(version = "1.0")]
struct Opts {
    #[command(subcommand)]
    subcmd: SubCommand,
}

#[derive(Subcommand)]
enum SubCommand {
    Generate(Generate),
}

/// Generates example test fixtures from the code.
///
/// Do not use with day to day development - for example to fix an error in serialization code by
/// replacing the fixture with possibly invalid code.
#[derive(Parser)]
struct Generate {
    /// Path to fixtures directory.
    #[arg(short, long)]
    output: PathBuf,
}

impl Generate {
    fn run(self) -> anyhow::Result<()> {
        let fixtures = generators::make_abi_test_fixtures()?;

        for Fixture::ABI {
            name: file_name,
            fixture,
        } in fixtures
        {
            let output_path = {
                let mut output_path = self.output.clone();
                output_path.push(ABI_TEST_FIXTURES);
                output_path.push(file_name + ".json");
                output_path
            };

            let file = File::create(&output_path)
                .context(format!("Unable to create output file {:?}", output_path))?;
            let buffered_writer = BufWriter::new(file);
            serde_json::to_writer_pretty(buffered_writer, &fixture)?;
        }

        Ok(())
    }
}

fn main() -> anyhow::Result<()> {
    let opts: Opts = Opts::parse();
    match opts.subcmd {
        SubCommand::Generate(generate) => generate.run(),
    }
}
