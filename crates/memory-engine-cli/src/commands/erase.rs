//! `erase` — the one maintenance command that deletes (#1023, ADR-0020 §8).
//!
//! It deletes facts, or every fact and event a machine wrote, then purges the store's files
//! of their earlier copies, once however many facts it took (#1204). It writes the store, so
//! it takes the store lock and refuses while the server runs. Backups keep their copies.

use std::path::Path;

use memory_engine::types::{EraseReport, EraseTarget};

use crate::db::open_engine_writable_or_event_log;
use crate::output::OutputFormat;

#[derive(clap::Args)]
pub struct EraseArgs {
    #[command(flatten)]
    target: Target,
    /// Also drop the receipt the memory's import left, so sending its file again creates it again.
    /// Refused for a fact that no memory file or claude-mem upload created, and for a forgotten text
    #[arg(long, conflicts_with_all = ["machine", "prompt"])]
    with_receipt: bool,
    /// List what would be deleted and write nothing: no row kept, no purge
    #[arg(long)]
    dry_run: bool,
}

#[derive(clap::Args)]
#[group(required = true, multiple = false)]
struct Target {
    /// A fact to delete, by id; repeat it to delete several in one run, with one purge
    #[arg(long)]
    fact: Vec<i64>,
    /// The machine whose facts and events to delete, by name
    #[arg(long)]
    machine: Option<String>,
    /// A prompt to take out of recall for good, by the negative ID `recall` shows. Its text
    /// stays in the event log: only `--machine` removes it from there
    #[arg(long, allow_negative_numbers = true, value_parser = clap::value_parser!(i64).range(..0))]
    prompt: Option<i64>,
}

pub async fn run(db: &Path, args: &EraseArgs, format: OutputFormat) -> anyhow::Result<()> {
    let mut wanted = args.target.fact.clone();
    wanted.sort_unstable();
    wanted.dedup();
    let target = match (wanted.as_slice(), &args.target.machine, args.target.prompt) {
        ([_, ..], _, _) if args.with_receipt => EraseTarget::FactsWithReceipts(wanted.clone()),
        ([id], _, _) => EraseTarget::Fact(*id),
        ([], Some(machine), _) => EraseTarget::Machine(machine.clone()),
        // A prompt's ID is its event's row, negated (#1339).
        ([], None, Some(id)) => EraseTarget::Prompt(id.saturating_neg()),
        ([], None, None) => unreachable!("clap requires exactly one target"),
        _ => EraseTarget::Facts(wanted.clone()),
    };
    // Opening writable migrates a store from an older schema, and a dry run writes nothing. A store
    // that records no dimension (events and no fact) opens at a runtime one that is never recorded.
    let (mut engine, event_only) = open_engine_writable_or_event_log(db, !args.dry_run)?;
    let report = if args.dry_run {
        engine.erase_dry_run(&target).await?
    } else {
        engine.erase(&target).await?
    };
    // The rows are gone whatever close does: its error must not hide the report or the retry.
    // Not a dry run's: closing rewrites the snapshot sidecar, and nothing changed to persist. Not an
    // events-only store's either: the vector index it would write is the runtime dimension's.
    let closed = if args.dry_run || event_only {
        Ok(false)
    } else {
        engine.close().await
    };
    print_report(&report, format, args.dry_run, !wanted.is_empty())?;
    let then = closed
        .as_ref()
        .err()
        .map(|e| format!("; closing the store then failed: {e}"))
        .unwrap_or_default();
    let missing: Vec<i64> = wanted
        .iter()
        .copied()
        .filter(|id| !report.erased_facts.contains(id))
        .collect();
    let no_prompt = args
        .target
        .prompt
        .filter(|_| report.deleted.get("prompts").is_none_or(|n| *n == 0));
    let not_found = match missing.as_slice() {
        [] => no_prompt.map(|id| format!("prompt {id} not found")),
        [id] => Some(format!("fact {id} not found")),
        ids => Some(format!("facts {} not found", join(ids).replace(',', ", "))),
    };
    if args.dry_run {
        return match not_found {
            Some(missing) => anyhow::bail!("{missing}; dry run, nothing written"),
            None => Ok(()),
        };
    }
    if let Some(cause) = &report.purge_error {
        let command = shell_command(
            std::env::args_os()
                .skip(1)
                .map(|arg| arg.to_string_lossy().into_owned()),
        );
        anyhow::bail!(
            "erased, not purged: {cause}; free disk space, stop any reader, then run this same \
             command again: memory-engine-cli {command}{then}"
        );
    }
    if let Some(missing) = not_found {
        anyhow::bail!("{missing}; purged{then}");
    }
    closed?;
    Ok(())
}

fn print_report(
    report: &EraseReport,
    format: OutputFormat,
    dry_run: bool,
    by_fact: bool,
) -> anyhow::Result<()> {
    // A prompt's erasure leaves its text in its event (#1339): say so where it is done.
    let text_kept = matches!(report.target, EraseTarget::Prompt(_))
        && report.deleted.get("prompts").is_some_and(|n| *n > 0);
    match format {
        OutputFormat::Json => crate::output::print_json(&report)?,
        OutputFormat::Table => {
            let counts: Vec<String> = report
                .deleted
                .iter()
                .map(|(kind, n)| format!("{kind}={n}"))
                .collect();
            let (verb, facts) = if dry_run {
                ("would erase", "would erase facts")
            } else {
                ("erased", "erased facts")
            };
            println!("{verb}: {}", counts.join(" "));
            if by_fact {
                println!("{facts}: {:?}", report.erased_facts);
            }
            if !report.copies.is_empty() {
                println!("copies left: {:?}", report.copies);
            }
            if !report.orphaned.is_empty() {
                println!("orphaned (still expired): {:?}", report.orphaned);
            }
            if text_kept {
                println!("{TEXT_KEPT}");
            }
        }
        OutputFormat::Plain => {
            if dry_run {
                println!("dry_run=true");
            }
            for (kind, n) in &report.deleted {
                println!("{kind}={n}");
            }
            if by_fact {
                println!("erased_facts={}", join(&report.erased_facts));
                println!("copies={}", join(&report.copies));
            }
            if text_kept {
                println!("text_kept_in_event=true");
            }
        }
    }
    Ok(())
}

/// What `erase --prompt` does not do, printed with what it did.
const TEXT_KEPT: &str =
    "the prompt's text stays in its event: only `erase --machine` removes it from the log";

fn join(ids: &[i64]) -> String {
    ids.iter()
        .map(ToString::to_string)
        .collect::<Vec<_>>()
        .join(",")
}

/// The arguments as a POSIX shell command line that pastes back as the same arguments.
fn shell_command(args: impl Iterator<Item = String>) -> String {
    args.map(|arg| {
        if !arg.is_empty()
            && arg
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"-_./=:,@+%".contains(&b))
        {
            arg
        } else {
            format!("'{}'", arg.replace('\'', r"'\''"))
        }
    })
    .collect::<Vec<_>>()
    .join(" ")
}

#[cfg(test)]
mod tests {
    use super::shell_command;

    #[test]
    fn the_retry_command_quotes_what_the_shell_would_split() {
        let args = [
            "--db",
            "/data/my store.db",
            "erase",
            "--machine",
            "it's",
            "",
        ];
        assert_eq!(
            shell_command(args.into_iter().map(String::from)),
            r"--db '/data/my store.db' erase --machine 'it'\''s' ''"
        );
    }
}
