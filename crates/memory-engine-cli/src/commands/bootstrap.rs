//! `bootstrap`: import your own Claude Code session logs and memory files into a store.
//!
//! Two kinds of source, either or both in one run:
//!   - `--jsonl-dir`: session transcripts, such as `~/.claude/projects`;
//!   - `--memory-dir`: native `.md` memory files (each `MEMORY.md` index and activity log is left out).
//!
//! Both go through the reader and the import of the server's backfill route (#1172), so everything
//! is redacted before it is written, a second run adds only what is new, and `--dry-run` shows what
//! would be stored. The files are only read.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::Context as _;
use memory_engine::bootstrap::{BootstrapConfig, BootstrapReport, FileOutcome};
use memory_engine::traits::EmbeddingProvider;
use memory_engine::{Backoff, MemoryEngine, NextEmbedding, Settled};

use crate::commands::embedding_args::EmbeddingArgs;
use crate::commands::status::escape_controls;
use crate::commands::upload::{self, DevRoot};
use crate::db::{
    create_engine, ensure_store_absent, ensure_store_exists, load_denylist, lock_store,
    open_engine_writable_or_event_log, open_locked_with_embedder, written_by_the_service,
};
use crate::output::{OutputFormat, print_json, shell_command};

/// After this many failed answers in a row, the embedder is taken to be failing every text.
const FAILURES_IN_A_ROW: u32 = 3;

#[derive(clap::Args)]
#[allow(clippy::struct_excessive_bools)] // each is a flag of the command line
pub struct BootstrapArgs {
    /// Directory of Claude Code session transcripts, such as ~/.claude/projects: every `.jsonl` at any
    /// depth but those under `subagents/`
    #[arg(long)]
    jsonl_dir: Option<PathBuf>,

    /// Directory of Claude Code memory files, such as one project's `memory/`: every `.md` at any
    /// depth. Each `MEMORY.md` index is left out, and each log of dated entries
    #[arg(long)]
    memory_dir: Option<PathBuf>,

    /// Show what the import would store, and store nothing. Needs no embedder, and no store: without
    /// one at --db it previews a new one
    #[arg(long)]
    dry_run: bool,

    /// The embedder of the memories: --embed-url and --embed-model are required, but on a dry run
    #[command(flatten)]
    embed: EmbeddingArgs,

    /// Scope path every memory is filed under, such as `project:my-app` [default: the root]
    #[arg(long)]
    scope: Option<String>,

    /// Also import the transcripts that an older release bootstrapped by keywords. Their old
    /// facts stay beside the new ones
    #[arg(long)]
    reprocess: bool,

    /// Create a new database (requires `--embed-dim`)
    #[arg(long)]
    create: bool,

    /// Embedding dimension (required with `--create`)
    #[arg(long)]
    embed_dim: Option<usize>,

    /// Send the files to the memory-engine server at this address instead, each under the project it
    /// came from. The server redacts and embeds them; no --db and no embedder is used
    #[arg(long, conflicts_with_all = ["create", "embed_dim", "scope", "reprocess"])]
    server_url: Option<String>,

    /// The file whose first line is this machine's token [default: the Claude Code plugin's,
    /// ~/.config/memory-engine/secrets/token]
    #[arg(long, requires = "server_url")]
    token_file: Option<PathBuf>,

    /// The plugin's `dev_root` option, for the folders that have no usable git remote
    #[arg(long, requires = "server_url", value_parser = crate::project::parse_dev_root)]
    dev_root: Option<String>,

    /// The plugin has no `dev_root`: file the folders without a usable remote under the machine
    #[arg(long, requires = "server_url", conflicts_with = "dev_root")]
    no_dev_root: bool,

    /// The folder of the project that every file of this run is of, for one that moved or is gone
    #[arg(long, requires = "server_url")]
    project: Option<PathBuf>,
}

impl BootstrapArgs {
    /// Whether the files go to a server, so that no store is opened.
    pub const fn to_server(&self) -> bool {
        self.server_url.is_some()
    }
}

/// `bootstrap --server-url`.
///
/// # Errors
///
/// As [`upload::run`], and a directory given that is none.
pub async fn send(args: &BootstrapArgs, format: OutputFormat) -> anyhow::Result<()> {
    ensure_sources(args.jsonl_dir.as_deref(), args.memory_dir.as_deref())?;
    let request = upload::Request {
        url: args.server_url.as_deref().unwrap_or_default(),
        token_file: args.token_file.as_deref(),
        jsonl_dir: args.jsonl_dir.as_deref(),
        memory_dir: args.memory_dir.as_deref(),
        dev_root: match (&args.dev_root, args.no_dev_root) {
            (Some(dir), _) => DevRoot::Is(dir),
            (None, true) => DevRoot::None,
            (None, false) => DevRoot::NotSaid,
        },
        project: args.project.as_deref(),
        dry_run: args.dry_run,
    };
    upload::run(&request, format).await
}

/// At least one source, and each one given a directory. `run` checks this before the store
/// opens, so a run refused for its input leaves an older store unmigrated.
fn ensure_sources(jsonl_dir: Option<&Path>, memory_dir: Option<&Path>) -> anyhow::Result<()> {
    anyhow::ensure!(
        jsonl_dir.is_some() || memory_dir.is_some(),
        "nothing to do: pass --jsonl-dir and/or --memory-dir"
    );
    for (flag, dir) in [("--jsonl-dir", jsonl_dir), ("--memory-dir", memory_dir)] {
        if let Some(dir) = dir {
            anyhow::ensure!(dir.is_dir(), "{flag} is not a directory: {}", dir.display());
        }
    }
    Ok(())
}

/// Import the directories given, the transcripts first: one report over both.
async fn import(
    engine: &MemoryEngine,
    args: &BootstrapArgs,
    config: &BootstrapConfig,
) -> anyhow::Result<BootstrapReport> {
    let mut report = BootstrapReport::default();
    if let Some(dir) = &args.jsonl_dir {
        report
            .files
            .extend(engine.bootstrap_directory(dir, config).await?.files);
    }
    if let Some(dir) = &args.memory_dir {
        report
            .files
            .extend(engine.bootstrap_memory_directory(dir, config).await?.files);
    }
    Ok(report)
}

/// What the run embedded, and why it stopped before the queue was empty.
#[derive(Default)]
struct EmbedRun {
    refused: usize,
    /// The last error the queue recorded, redacted.
    last_error: Option<String>,
    waiting: u64,
}

/// Give the waiting memories their vectors, one at a time, until none is due. The queue is the
/// store's: what an earlier run left is embedded too.
///
/// An embedder that cannot be reached or refuses the key ends the run; one that fails a text goes
/// on with the next, unless it fails [`FAILURES_IN_A_ROW`].
async fn embed_waiting(
    engine: &MemoryEngine,
    embedder: Arc<dyn EmbeddingProvider>,
) -> anyhow::Result<EmbedRun> {
    let fingerprint = embedder.fingerprint();
    let mut run = EmbedRun::default();
    let mut failures = 0;
    while let NextEmbedding::Due(item) = engine.next_embedding().await? {
        let (provider, text) = (Arc::clone(&embedder), item.content.clone());
        let vector = tokio::task::spawn_blocking(move || provider.embed(&text))
            .await
            .context("the embed call failed")?;
        match engine
            .settle_embedding(&item, vector, &fingerprint, Backoff::DEFAULT)
            .await?
        {
            Settled::Embedded => failures = 0,
            Settled::Rejected => {
                failures = 0;
                run.refused += 1;
            }
            Settled::Retrying => {
                failures += 1;
                if failures == FAILURES_IN_A_ROW {
                    break;
                }
            }
            Settled::Unreachable | Settled::KeyRejected => break,
        }
    }
    let status = engine.embed_queue_status().await?;
    run.waiting = status.waiting;
    run.last_error = status.last_error;
    Ok(run)
}

pub async fn run(db: &Path, args: &BootstrapArgs, format: OutputFormat) -> anyhow::Result<()> {
    // The input first, before the store lock: a run refused for its input must not have
    // migrated an older store or created a new one.
    ensure_sources(args.jsonl_dir.as_deref(), args.memory_dir.as_deref())?;
    let denylist = load_denylist()?;
    let config = BootstrapConfig {
        scope: args.scope.clone(),
        denylist: denylist.clone(),
        reprocess: args.reprocess,
        dry_run: args.dry_run,
    };
    if args.create {
        ensure_store_absent(db)?;
    }
    if args.dry_run {
        return preview(db, args, &config, format).await;
    }

    // On --create the embedder is validated before the file exists: a misconfigured one must not
    // leave an empty database behind (#681). On an existing store it is built under the lock, and
    // the open declares its identity: a store that records another one is refused before it
    // migrates (#1132).
    let (mut engine, embedder) = if args.create {
        let embed_dim = args
            .embed_dim
            .context("--embed-dim is required when using --create")?;
        let embedder = args.embed.build_required_blocking(embed_dim).await?;
        (create_engine(db, embed_dim, Some(denylist))?, embedder)
    } else {
        ensure_store_exists(db)?;
        let lock = lock_store(db)?;
        ensure_embedded(db)?;
        open_locked_with_embedder(db, lock, args.embed_dim, &args.embed, Some(denylist)).await?
    };
    let report = import(&engine, args, &config).await?;
    let waiting = engine.embed_queue_status().await?.waiting;
    if waiting > 0 {
        eprintln!("embedding {waiting} memories");
    }
    let vectors = embed_waiting(&engine, Arc::new(embedder)).await?;
    // Flush the sidecar snapshot before the engine drops (#728 review C).
    let closed = engine.close().await;
    print_report(&report, false, format)?;
    let cause = vectors.last_error.as_deref().map(escape_controls);
    let cause = cause.as_deref().unwrap_or("no error was recorded");
    if vectors.refused > 0 {
        eprintln!(
            "the embedder refused {} memories for good; a search finds them by their words only. \
             The last error: {cause}",
            vectors.refused
        );
    }
    if vectors.waiting > 0 {
        anyhow::bail!(
            "{} memories are stored and wait for their vectors; a search finds them by their words \
             until then. The last error: {cause}\nTo embed them, run: memory-engine-cli {}",
            vectors.waiting,
            shell_command(again(
                std::env::args_os()
                    .skip(1)
                    .map(|arg| arg.to_string_lossy().into_owned())
            ))
        );
    }
    closed?;
    Ok(())
}

/// The arguments of a run that goes on where this one stopped: the store exists now, and records its
/// dimension. A key given on the command line, alone or in the embedder's URL, is not repeated.
fn again(args: impl Iterator<Item = String>) -> impl Iterator<Item = String> {
    let mut args = args;
    std::iter::from_fn(move || {
        loop {
            let arg = args.next()?;
            let (flag, value) = match arg.split_once('=') {
                Some((flag, value)) if flag.starts_with("--") => (flag, Some(value)),
                _ => (arg.as_str(), None),
            };
            match (flag, value) {
                ("--create", _) | ("--embed-dim", Some(_)) => {}
                ("--embed-dim", None) => drop(args.next()),
                ("--embed-api-key", _) => {
                    if value.is_none() {
                        args.next();
                    }
                    return Some("--embed-api-key=<key>".to_owned());
                }
                ("--embed-url", _) => {
                    let url = value.map(str::to_owned).or_else(|| args.next())?;
                    return Some(format!("--embed-url={}", without_key(&url)));
                }
                _ => return Some(arg),
            }
        }
    })
}

/// `url` with `<key>` for its userinfo and its query, where a gateway may take a key.
fn without_key(url: &str) -> String {
    let (url, query) = url
        .split_once('?')
        .map_or((url, ""), |(url, _)| (url, "?<key>"));
    let (scheme, rest) = url.split_once("://").unwrap_or(("", url));
    let (host, path) = rest.split_at(rest.find('/').unwrap_or(rest.len()));
    let host = host
        .rsplit_once('@')
        .map_or_else(|| host.to_owned(), |(_, host)| format!("<key>@{host}"));
    format!("{scheme}://{host}{path}{query}")
}

/// A store the memory service writes is not for this command: the memories would be filed where no
/// session looks for them.
fn ensure_embedded(db: &Path) -> anyhow::Result<()> {
    anyhow::ensure!(
        !written_by_the_service(db)?,
        "this store belongs to the memory service, whose sessions would not find what `bootstrap` \
         files in it: send the files to the running server with --server-url instead \
         (docs/usage/bootstrapping-sessions.md)"
    );
    Ok(())
}

/// Show what the import would store. A store at `db` is opened at its present schema and left as it
/// is; without one, the preview is that of a new store, in memory.
async fn preview(
    db: &Path,
    args: &BootstrapArgs,
    config: &BootstrapConfig,
    format: OutputFormat,
) -> anyhow::Result<()> {
    let report = if db.exists() {
        ensure_store_exists(db)?;
        // Not closed: closing rewrites the snapshot sidecar, and nothing changed.
        let (engine, _) = open_engine_writable_or_event_log(db, false, None)?;
        // Under the lock the open took: no server writes the store from here on.
        ensure_embedded(db)?;
        import(&engine, args, config).await?
    } else {
        eprintln!("no store at {}: this previews a new one", db.display());
        // An import computes no vector, so the dimension does not matter.
        let engine = MemoryEngine::builder(1).build()?;
        import(&engine, args, config).await?
    };
    print_report(&report, true, format)
}

/// What both reports say of an activity log (#1383): among the files with nothing new, a note taken
/// for a log would go unseen.
pub const SKIPPED_LOG: &str = "skipped, a log of dated entries";

/// Whether the reader of a file, by its `census`, took it for an activity log.
pub fn skipped_as_log(census: &serde_json::Value) -> bool {
    !census["skipped"]["log"].is_null()
}

/// The report: each file that adds something or was left out, and the sums. The texts of the memories
/// and the sample of the events are in the JSON only, where no control character of a log reaches the
/// terminal.
fn print_report(
    report: &BootstrapReport,
    dry_run: bool,
    format: OutputFormat,
) -> anyhow::Result<()> {
    let sums = report.totals();
    match format {
        OutputFormat::Json => print_json(&serde_json::json!({
            "dry_run": dry_run,
            "totals": sums,
            "files": report.files,
        }))?,
        OutputFormat::Table => {
            for file in &report.files {
                let name = escape_controls(&file.file);
                match file.outcome {
                    FileOutcome::Imported if skipped_as_log(&file.census) => {
                        println!("{name}: {SKIPPED_LOG}");
                    }
                    FileOutcome::Imported if file.events == 0 => {}
                    FileOutcome::Imported => println!(
                        "{name}: {} memories, {} events, {} redacted",
                        file.memories.len(),
                        file.events,
                        file.redacted
                    ),
                    FileOutcome::OlderImport => {
                        println!("{name}: left out, imported by an older release (--reprocess)");
                    }
                    FileOutcome::Refused(why) => println!("{name}: refused, {why}"),
                }
            }
            println!(
                "{}: {} files, {} with nothing new, {} imported by an older release, {} refused",
                if dry_run { "Would import" } else { "Imported" },
                sums.files,
                sums.unchanged,
                sums.older_imports,
                sums.refused_files
            );
            println!(
                "  memories: {} created, {} reinforced, {} kept out by a forget",
                sums.created, sums.reinforced, sums.blocked
            );
            println!(
                "  events:   {} stored, {} the store cannot take",
                sums.events, sums.refused_events
            );
            println!("  redacted: {} secrets", sums.redacted);
            if dry_run {
                println!(
                    "Nothing was stored. An entry that two files share counts in both. Read the texts \
                     with --format json, then run the command without --dry-run."
                );
            }
        }
        OutputFormat::Plain => println!(
            "dry_run={dry_run} files={} unchanged={} older_imports={} refused_files={} events={} \
             refused_events={} created={} reinforced={} blocked={} redacted={}",
            sums.files,
            sums.unchanged,
            sums.older_imports,
            sums.refused_files,
            sums.events,
            sums.refused_events,
            sums.created,
            sums.reinforced,
            sums.blocked,
            sums.redacted
        ),
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_retry_creates_nothing_and_shows_no_key() {
        let args = "--db m.db bootstrap --jsonl-dir a=b --create --embed-dim 768 --embed-api-key k1 \
                    --embed-api-key=k2 --embed-dim=768 --embed-url https://u:k3@h:1/v1/e?key=k4 \
                    --embed-url=http://localhost:11434/v1/e --embed-model m";
        let again: Vec<String> = again(args.split_whitespace().map(str::to_owned)).collect();
        assert_eq!(
            again.join(" "),
            "--db m.db bootstrap --jsonl-dir a=b --embed-api-key=<key> --embed-api-key=<key> \
             --embed-url=https://<key>@h:1/v1/e?<key> --embed-url=http://localhost:11434/v1/e \
             --embed-model m"
        );
    }
}
