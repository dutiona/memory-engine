//! `index-prompts` — keep, once, the prompts the store already holds as events (#1352).
//!
//! A release before #1339 stored each prompt as an event and kept none for `recall`. This
//! command walks those events and keeps the ones the rule of a live prompt keeps. It writes
//! the store, so it takes the store lock and refuses while the server runs; a dry run takes
//! the lock too, so that its counts are those of the write that follows. No format prints a
//! prompt's text.

use std::path::Path;

use memory_engine::prompts::IndexReport;

use crate::db::{load_denylist, open_engine_writable_or_event_log};
use crate::output::OutputFormat;

#[derive(clap::Args)]
pub struct IndexPromptsArgs {
    /// Count what a run would keep and skip, and write nothing
    #[arg(long)]
    dry_run: bool,
}

pub async fn run(db: &Path, args: &IndexPromptsArgs, format: OutputFormat) -> anyhow::Result<()> {
    // The list is read before the store is opened: one that is named and cannot be read stops
    // the run with nothing touched. An empty list is normal.
    let denylist = load_denylist()?;
    // Opening writable migrates a store from an older schema, and a dry run writes nothing: it
    // refuses such a store and names `migrate`.
    let (mut engine, no_dimension) =
        open_engine_writable_or_event_log(db, !args.dry_run, Some(denylist))?;
    anyhow::ensure!(
        !no_dimension,
        "this store records no embedding dimension (it holds no memory): its prompts could get \
         no vector, so nothing was indexed"
    );
    let report = engine.index_stored_prompts(args.dry_run).await;
    // Not a dry run's: closing rewrites the snapshot sidecar, and nothing changed to persist.
    let closed = if args.dry_run {
        Ok(false)
    } else {
        engine.close().await
    };
    let report = report?;
    print(&report, format)?;
    closed
        .map(|_| ())
        .map_err(|e| anyhow::anyhow!("the prompts are indexed; closing the store then failed: {e}"))
}

fn print(report: &IndexReport, format: OutputFormat) -> anyhow::Result<()> {
    let groups = [
        ("skipped", &report.skipped),
        ("opens", &report.openings),
        ("size", &report.sizes),
        ("source", &report.sources),
    ];
    match format {
        OutputFormat::Json => crate::output::print_json(report)?,
        OutputFormat::Plain => {
            println!("dry_run={}", report.dry_run);
            println!("events={}", report.events);
            println!("kept={}", report.kept);
            println!("bytes={}", report.bytes);
            println!("blocks={}", report.blocks);
            println!("unmatched_blocks={}", report.unmatched_blocks);
            for (name, counts) in groups {
                for (key, n) in counts {
                    println!("{name}.{}={n}", key.replace(' ', "_"));
                }
            }
        }
        OutputFormat::Table => {
            let verb = if report.dry_run { "would keep" } else { "kept" };
            println!(
                "{} prompt events without a row: {verb} {}, skipped {}",
                report.events,
                report.kept,
                report.events - report.kept
            );
            for (name, counts) in groups {
                let line: Vec<String> =
                    counts.iter().map(|(key, n)| format!("{key} {n}")).collect();
                if !line.is_empty() {
                    println!("  {name}: {}", line.join(", "));
                }
            }
            // A block that matches no prompt may be a prompt's, made under older redaction
            // rules: it would no longer hide it.
            println!(
                "  blocks that name no memory: {}, of which {} match no stored prompt",
                report.blocks, report.unmatched_blocks
            );
            // The text and its full-text index; a vector is 4 bytes a dimension, made by the
            // server's drain afterwards, memories first.
            println!(
                "  about {} kB of text to store and index, and {} vectors for the server to make",
                report.bytes * 2 / 1_000,
                report.kept
            );
        }
    }
    Ok(())
}
