//! Variant capacity benchmarks (issue #8).
//!
//! `variant-bench generate` fills a new database with services, running
//! experiments, units, sticky assignments, impressions and conversions,
//! shaped like real traffic, and writes a manifest (API keys, ids, the
//! dashboard login) that the load scripts read.
//!
//! `variant-bench load` runs request scenarios against a server on such a
//! database and reports throughput and latency per concurrency step.
//!
//! `variant-bench run` does it all: datasets, a server per dataset, every
//! scenario, and a results file.
//!
//! `variant-bench dashboard` measures the dashboard as data grows: page and
//! refresh time, the app API next to a refreshing dashboard, and size.
//!
//! `variant-bench journeys` measures user journeys as they grow: the
//! overview, funnel and paths pages, the daily rollup, ingest, and size.

mod dashboard;
mod generate;
mod journeys;
mod load;
mod rng;
mod run;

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
    /// Run load scenarios against a server on a generated database.
    Load(load::Args),
    /// Everything in one command: datasets, a server per dataset, all scenarios, a results file.
    Run(run::Args),
    /// The dashboard as data grows: page and refresh time, the app API next to it, size.
    Dashboard(dashboard::Args),
    /// User journeys as they grow: overview, funnel and paths pages, rollups, ingest, size.
    Journeys(journeys::Args),
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    match Cli::parse().command {
        Command::Generate(args) => generate::run(args).await,
        Command::Load(args) => load::run(args).await,
        Command::Run(args) => run::run(args).await,
        Command::Dashboard(args) => dashboard::run(args).await,
        Command::Journeys(args) => journeys::run(args).await,
    }
}
