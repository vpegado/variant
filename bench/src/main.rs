//! Variant capacity benchmarks (issue #8).
//!
//! `variant-bench generate` fills a new database with services, running
//! experiments, units, sticky assignments, impressions and conversions,
//! shaped like real traffic, and writes a manifest (API keys, ids, the
//! dashboard login) that the load scripts read.

mod generate;
mod rng;

use clap::{Parser, Subcommand};

#[derive(Parser)]
#[command(version, about = "Capacity benchmarks for Variant")]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Fill a new database with generated services, experiments and events.
    Generate(generate::Args),
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    match Cli::parse().command {
        Command::Generate(args) => generate::run(args).await,
    }
}
