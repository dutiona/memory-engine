mod commands;
mod db;
mod output;
mod project;

use std::path::{Path, PathBuf};
use std::process::ExitCode;

use clap::error::ErrorKind;
use clap::{CommandFactory, Parser, Subcommand};

use output::OutputFormat;

/// memory-engine-cli — operator tool for agent memory databases
#[derive(Parser)]
#[command(
    name = "memory-engine-cli",
    version,
    about = "Operator tool for agent memory databases",
    long_about = "memory-engine-cli is a command-line tool for memory-engine databases.\n\n\
        It provides inspection (stats, query, explain), data portability (export/import),\n\
        and bulk ingestion (batch-ingest) for agent memory.",
    after_help = "Set MEMORY_ENGINE_DB to avoid passing --db on every invocation."
)]
struct Cli {
    /// Path to the memory-engine `SQLite` database; every command needs it but `bootstrap --server-url`
    /// (`nightly` reads it, or the operator key beside it when it asks the server)
    #[arg(long, env = "MEMORY_ENGINE_DB")]
    db: Option<PathBuf>,

    /// Output format
    #[arg(long, default_value = "table")]
    format: OutputFormat,

    #[command(subcommand)]
    command: Commands,
}

#[derive(Subcommand)]
enum Commands {
    /// Show engine statistics
    Stats,
    /// View fact details
    Inspect {
        /// Fact ID
        id: i64,
    },
    /// Explain why a fact is active, forgotten, pinned, or due
    Explain {
        /// Fact ID
        id: i64,
    },
    /// Search facts by text (hybrid FTS5 + vector search)
    Query(commands::query::QueryArgs),
    /// Export engine state to file (JSON, `SQLite`, compressed)
    Export(commands::export::ExportArgs),
    /// Import a JSON snapshot into a new database
    Import(commands::import::ImportArgs),
    /// Dump facts or events to stdout (debug/inspection)
    Dump(commands::dump::DumpArgs),
    /// Add a fact to the database with pre-computed embedding
    AddFact(commands::add_fact::AddFactArgs),
    /// Run a dream cycle with a selectable backend (dream-cycle or llm)
    Consolidate(commands::consolidate::ConsolidateArgs),
    /// Ingest facts from a JSONL file via an embedding API
    BatchIngest(commands::batch_ingest::BatchIngestArgs),
    /// Import historical memory from session `.jsonl` and/or native `.md` dirs
    Bootstrap(commands::bootstrap::BootstrapArgs),
    /// Record an outcome signal (positive/negative/neutral) for a fact
    RecordOutcome(commands::record_outcome::RecordOutcomeArgs),
    /// Show aggregated outcome counts for a fact
    OutcomeCounts(commands::outcome_counts::OutcomeCountsArgs),
    /// Expire facts whose decayed importance falls below a threshold. Writes the store: run
    /// it with the server stopped
    Prune(commands::prune::PruneArgs),
    /// Reverse a forget: return a forgotten fact, or a forgotten prompt, to recall. Writes the
    /// store: run it with the server stopped
    Unforget {
        /// Fact ID, or a prompt's negative ID
        #[arg(allow_negative_numbers = true)]
        id: i64,
    },
    /// Delete a fact, or every fact and event a machine wrote: the one operation that
    /// deletes. Writes the store: run it with the server stopped
    Erase(commands::erase::EraseArgs),
    /// Keep, once, the prompts the store already holds as events, so `recall` finds those sent
    /// before prompts were kept. Prints counts and no text. Writes the store: run it with the
    /// server stopped
    IndexPrompts(commands::index_prompts::IndexPromptsArgs),
    /// Correct the lane of captured events by appending an audited maintenance record. Writes
    /// the store: run it with the server stopped
    Relane(commands::relane::RelaneArgs),
    /// Apply pending schema migrations (use --check for a dry-run)
    Migrate(commands::migrate::MigrateArgs),
    /// Report the database schema version vs the binary's `CURRENT_SCHEMA_VERSION`
    Schema,
    /// Report the embedding queue (waiting, failed, paused, last success and error) and the
    /// nightly job's last run. Read-only, without the engine: safe beside a running server
    Status,
    /// Ask the running server for a nightly run and print its report, each held proposal as
    /// `<unit>/<position>`: opens no store and takes no lock; --db names the store whose
    /// operator key it sends. With `list` or `show`, read the runs the store keeps instead,
    /// read-only; with `apply`, `reject` or `revert`, ask the server to decide a held proposal
    Nightly(commands::nightly::NightlyArgs),
}

/// The store of a command that opens one: every command but `nightly` and `bootstrap --server-url`,
/// which ask the running server. Without it, exit as `clap` does for a required argument.
fn store(db: Option<&Path>) -> &Path {
    db.unwrap_or_else(|| {
        Cli::command()
            .error(
                ErrorKind::MissingRequiredArgument,
                "the following required arguments were not provided:\n  --db <DB>",
            )
            .exit()
    })
}

#[tokio::main]
async fn main() -> ExitCode {
    let cli = Cli::parse();
    let db = cli.db.as_deref();

    // Most commands return `Result<()>` (mapped to SUCCESS); `migrate`/`schema` own
    // their exit code (non-zero = pending/mismatch status, not an error).
    let result: anyhow::Result<ExitCode> = match cli.command {
        Commands::Stats => commands::stats::run(store(db), cli.format)
            .await
            .map(|()| ExitCode::SUCCESS),
        Commands::Inspect { id } => commands::inspect::run(store(db), id, cli.format)
            .await
            .map(|()| ExitCode::SUCCESS),
        Commands::Explain { id } => commands::explain::run(store(db), id, cli.format)
            .await
            .map(|()| ExitCode::SUCCESS),
        Commands::Query(ref args) => commands::query::run(store(db), args, cli.format)
            .await
            .map(|()| ExitCode::SUCCESS),
        Commands::Export(ref args) => commands::export::run(store(db), args)
            .await
            .map(|()| ExitCode::SUCCESS),
        Commands::Import(ref args) => commands::import::run(store(db), args)
            .await
            .map(|()| ExitCode::SUCCESS),
        Commands::Dump(ref args) => commands::dump::run(store(db), args, cli.format)
            .await
            .map(|()| ExitCode::SUCCESS),
        Commands::AddFact(ref args) => commands::add_fact::run(store(db), args, cli.format)
            .await
            .map(|()| ExitCode::SUCCESS),
        Commands::Consolidate(ref args) => commands::consolidate::run(store(db), args, cli.format)
            .await
            .map(|()| ExitCode::SUCCESS),
        Commands::BatchIngest(ref args) => commands::batch_ingest::run(store(db), args, cli.format)
            .await
            .map(|()| ExitCode::SUCCESS),
        Commands::Bootstrap(ref args) if args.to_server() => {
            commands::bootstrap::send(args, cli.format)
                .await
                .map(|()| ExitCode::SUCCESS)
        }
        Commands::Bootstrap(ref args) => commands::bootstrap::run(store(db), args, cli.format)
            .await
            .map(|()| ExitCode::SUCCESS),
        Commands::RecordOutcome(ref args) => {
            commands::record_outcome::run(store(db), args, cli.format)
                .await
                .map(|()| ExitCode::SUCCESS)
        }
        Commands::OutcomeCounts(ref args) => {
            commands::outcome_counts::run(store(db), args, cli.format)
                .await
                .map(|()| ExitCode::SUCCESS)
        }
        Commands::Prune(ref args) => commands::prune::run(store(db), args, cli.format)
            .await
            .map(|()| ExitCode::SUCCESS),
        Commands::Unforget { id } => commands::unforget::run(store(db), id, cli.format)
            .await
            .map(|()| ExitCode::SUCCESS),
        Commands::Erase(ref args) => commands::erase::run(store(db), args, cli.format)
            .await
            .map(|()| ExitCode::SUCCESS),
        Commands::IndexPrompts(ref args) => {
            commands::index_prompts::run(store(db), args, cli.format)
                .await
                .map(|()| ExitCode::SUCCESS)
        }
        Commands::Relane(ref args) => commands::relane::run(store(db), args, cli.format)
            .await
            .map(|()| ExitCode::SUCCESS),
        Commands::Migrate(ref args) => commands::migrate::run(store(db), args, cli.format),
        Commands::Schema => commands::schema::run(store(db), cli.format),
        Commands::Status => {
            commands::status::run(store(db), cli.format).map(|()| ExitCode::SUCCESS)
        }
        Commands::Nightly(ref args) => commands::nightly::run(args, db, cli.format)
            .await
            .map(|()| ExitCode::SUCCESS),
    };

    match result {
        Ok(code) => code,
        Err(e) => {
            eprintln!("error: {e:#}");
            ExitCode::FAILURE
        }
    }
}
