use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::path::Path;

use memory_engine::types::Timestamp;
use memory_engine::types::lifecycle::MachineFolders;
use memory_engine::types::nightly::RunReport;
use memory_engine::{DenylistAtStart, DenylistState};
use serde::Serialize;

use super::nightly;
use crate::db::ensure_store_exists;
use crate::output::{self, OutputFormat};

/// Machine-readable embedding-queue and redaction report; an absent value is `null`.
#[derive(Serialize)]
struct StatusReport {
    waiting: u64,
    oldest_age_secs: Option<i64>,
    failed: u64,
    paused_since: Option<String>,
    pause_error: Option<String>,
    last_success_at: Option<String>,
    last_error_at: Option<String>,
    last_error: Option<String>,
    /// The prompts kept for `recall`, those with no vector yet and those the embedder refused
    /// (#1339): apart from the memories' queue above.
    prompts: memory_engine::PromptQueueStatus,
    /// Secrets redacted on write, store-wide (#1024).
    redacted: u64,
    /// Activities stored as sensitive-path stubs, store-wide (#1024).
    stubbed: u64,
    /// Lifecycle events whose body did not parse, held as metadata only (#1025).
    quarantined: u64,
    /// Deliveries the capture contract did not keep, by reason (#1171): store-wide, and it
    /// survives `erase --machine`.
    skipped: BTreeMap<String, u64>,
    /// The memory files that each machine keeps in step (#1432); `erase --machine` drops its line.
    memory_files: BTreeMap<String, MachineFiles>,
    /// What became of the author denylist at the last start of a server; `null` before one (#1356).
    hidden_names: Option<DenylistAtStart>,
    /// The nightly job's last run with the units it kept; `null` before the first (#1289).
    nightly: Option<RunReport>,
    /// What the owner decided on that run's proposals, by address (`<unit>/<position>`, #1396).
    nightly_decided: nightly::Decisions,
    /// How many of that run's proposals still wait: `nightly` keeps each unit's report as the
    /// run wrote it, so its `held` lists the decided ones too. `null` before the first run.
    nightly_held: Option<usize>,
}

/// One machine's memory files, over all its projects.
#[derive(Serialize)]
struct MachineFiles {
    /// When the client began to read the folder of the last sending applied.
    last_sent_at: Option<String>,
    /// Files whose current text the store holds, as of each project's last sending.
    in_step: usize,
    /// Files that could not be stored, as of each project's last sending.
    refused: usize,
    replaced: u64,
    set_aside: u64,
    too_large: u64,
    ends_without_project: u64,
}

impl MachineFiles {
    /// Every machine's, by name.
    fn read(db: &Path) -> anyhow::Result<BTreeMap<String, Self>> {
        let machines = memory_engine::read_memory_folders(db)?.into_iter();
        Ok(machines
            .map(|(name, folders)| (name, Self::of(&folders)))
            .collect())
    }

    fn of(folders: &MachineFolders) -> Self {
        let homes = || folders.homes.values();
        Self {
            last_sent_at: homes().map(|f| f.sent_at).max().map(|t| t.to_rfc3339()),
            in_step: homes().map(|f| f.files).sum(),
            refused: homes().map(|f| f.refused).sum(),
            replaced: folders.replaced,
            set_aside: folders.set_aside,
            too_large: folders.too_large,
            ends_without_project: folders.ends_without_project,
        }
    }
}

/// The nightly job's last run, what the owner decided on its proposals, and how many of them
/// still wait. A decided proposal is no longer held: the run is shown as `nightly show` shows it.
fn last_night(db: &Path) -> anyhow::Result<(Option<RunReport>, nightly::Decisions, Option<usize>)> {
    let Some(last) = memory_engine::read_last_nightly(db)? else {
        return Ok((None, nightly::Decisions::new(), None));
    };
    let decided = memory_engine::read_nightly_run(db, &last.run.run.to_utc_micros())?
        .map(|kept| kept.decided)
        .unwrap_or_default();
    // Counted on the proposals of the run as read here: a unit kept and decided between the two
    // reads is in neither.
    let waits = |unit: &memory_engine::types::nightly::RunUnit, position: usize| {
        unit.id
            .is_none_or(|id| !decided.contains_key(&format!("{id}/{position}")))
    };
    let waiting = last
        .units
        .iter()
        .map(|unit| {
            (0..unit.record.held.len())
                .filter(|&position| waits(unit, position))
                .count()
        })
        .sum();
    Ok((Some(last), decided, Some(waiting)))
}

/// Report the deferred-embedding queue (#1021), the redaction counters (#1024), the
/// quarantined lifecycle events (#1025) and the nightly job's last run (#1289).
///
/// Each read opens its own read-only connection: it builds no engine, takes no store lock and
/// never migrates, so it runs beside a live server. Exits 0 in every queue state; the
/// pause alarm is in the output.
// Sync, like `schema`: a read-only query on the DB file, no async engine call.
pub fn run(db: &Path, format: OutputFormat) -> anyhow::Result<()> {
    ensure_store_exists(db)?;
    let status = memory_engine::read_embed_queue_status(db)?;
    let prompts = memory_engine::read_prompt_queue_status(db)?;
    let counts = memory_engine::read_redaction_counts(db)?;
    let quarantined = memory_engine::read_quarantined(db)?;
    let skipped = memory_engine::read_capture_skips(db)?;
    let memory_files = MachineFiles::read(db)?;
    let hidden_names = memory_engine::read_denylist_state(db)?;
    let (nightly, nightly_decided, nightly_held) = last_night(db)?;
    let time = |t: Option<Timestamp>| t.map(|t| t.to_rfc3339());
    let report = StatusReport {
        waiting: status.waiting,
        oldest_age_secs: status
            .oldest_enqueued_at
            .map(|t| (Timestamp::now() - t).whole_seconds().max(0)),
        failed: status.failed,
        paused_since: time(status.paused_since),
        pause_error: status.pause_error,
        last_success_at: time(status.last_success_at),
        last_error_at: time(status.last_error_at),
        last_error: status.last_error,
        prompts,
        redacted: counts.redacted,
        stubbed: counts.stubbed,
        quarantined,
        skipped,
        memory_files,
        hidden_names,
        nightly_held,
        nightly,
        nightly_decided,
    };

    match format {
        OutputFormat::Json => output::print_json(&report)?,
        OutputFormat::Table => {
            print_table(&report);
            nightly::print(
                report.nightly.as_ref(),
                false,
                format,
                &report.nightly_decided,
            )?;
        }
        OutputFormat::Plain => {
            let value = |v: Option<&str>| v.map(escape_controls).unwrap_or_default();
            println!("waiting={}", report.waiting);
            println!(
                "oldest_age_secs={}",
                report
                    .oldest_age_secs
                    .map(|s| s.to_string())
                    .unwrap_or_default()
            );
            println!("failed={}", report.failed);
            println!("paused_since={}", value(report.paused_since.as_deref()));
            println!("pause_error={}", value(report.pause_error.as_deref()));
            println!(
                "last_success_at={}",
                value(report.last_success_at.as_deref())
            );
            println!("last_error_at={}", value(report.last_error_at.as_deref()));
            println!("last_error={}", value(report.last_error.as_deref()));
            println!("prompts.kept={}", report.prompts.kept);
            println!("prompts.waiting={}", report.prompts.waiting);
            println!("prompts.failed={}", report.prompts.failed);
            println!("redacted={}", report.redacted);
            println!("stubbed={}", report.stubbed);
            let (state, in_effect, ignored) = match report.hidden_names.map(|r| r.denylist) {
                None => ("", None, None),
                Some(DenylistState::Names { in_effect, ignored }) => {
                    ("names", Some(in_effect), Some(ignored))
                }
                Some(DenylistState::Empty) => ("empty", None, None),
                Some(DenylistState::NotSet) => ("not_set", None, None),
                Some(DenylistState::Unreadable) => ("unreadable", None, None),
            };
            let number = |n: Option<usize>| n.map(|n| n.to_string()).unwrap_or_default();
            println!("hidden_names.state={state}");
            println!("hidden_names.in_effect={}", number(in_effect));
            println!("hidden_names.ignored={}", number(ignored));
            println!(
                "hidden_names.started_at={}",
                time(report.hidden_names.map(|r| r.started_at)).unwrap_or_default()
            );
            println!("quarantined={}", report.quarantined);
            for (reason, total) in &report.skipped {
                println!("skipped.{reason}={total}");
            }
            print_memory_files(&report.memory_files);
            nightly::print(
                report.nightly.as_ref(),
                false,
                format,
                &report.nightly_decided,
            )?;
        }
    }
    Ok(())
}

/// The plain lines of each machine's memory files.
fn print_memory_files(machines: &BTreeMap<String, MachineFiles>) {
    for (machine, files) in machines {
        let last = files.last_sent_at.as_deref().unwrap_or_default();
        println!("memory_files.{machine}.last_sent_at={last}");
        for (name, count) in [
            ("in_step", files.in_step as u64),
            ("refused", files.refused as u64),
            ("replaced", files.replaced),
            ("set_aside", files.set_aside),
            ("too_large", files.too_large),
            ("ends_without_project", files.ends_without_project),
        ] {
            println!("memory_files.{machine}.{name}={count}");
        }
    }
}

fn print_table(report: &StatusReport) {
    let oldest = report
        .oldest_age_secs
        .map(|secs| format!(", oldest {}", age(secs)))
        .unwrap_or_default();
    println!(
        "embedding queue: {} waiting{oldest}; {} failed",
        report.waiting, report.failed
    );
    let error = |e: Option<&str>| escape_controls(e.unwrap_or_default());
    match &report.paused_since {
        Some(since) => println!(
            "paused: since {since}: {}",
            error(report.pause_error.as_deref())
        ),
        None => println!("paused: no"),
    }
    println!(
        "last embed success: {}",
        report.last_success_at.as_deref().unwrap_or("never")
    );
    match &report.last_error_at {
        Some(at) => println!(
            "last embed error: {at}: {}",
            error(report.last_error.as_deref())
        ),
        None => println!("last embed error: never"),
    }
    println!(
        "prompts: {} kept; {} waiting for a vector; {} failed",
        report.prompts.kept, report.prompts.waiting, report.prompts.failed
    );
    println!(
        "redaction: {} redacted, {} stubbed",
        report.redacted, report.stubbed
    );
    if let Some(record) = &report.hidden_names {
        let names = match record.denylist {
            DenylistState::Names {
                in_effect,
                ignored: 0,
            } => in_effect.to_string(),
            DenylistState::Names { in_effect, ignored } => {
                format!("{in_effect}, {ignored} ignored (shorter than 4 bytes)")
            }
            DenylistState::Empty | DenylistState::NotSet => "none".to_owned(),
            DenylistState::Unreadable => {
                "the list could not be read, built-in rules only".to_owned()
            }
        };
        println!(
            "hidden names: {names} (server start {})",
            record.started_at.to_rfc3339()
        );
    }
    print!("lifecycle: {} quarantined", report.quarantined);
    for (reason, total) in &report.skipped {
        print!("; skipped: {reason} {total}");
    }
    println!();
    for (machine, files) in &report.memory_files {
        println!(
            "memory files, {machine}: {} in step, {} refused; last sent {}; {} replaced, {} set \
             aside; {} folders too large; {} session ends without a project",
            files.in_step,
            files.refused,
            files.last_sent_at.as_deref().unwrap_or("never"),
            files.replaced,
            files.set_aside,
            files.too_large,
            files.ends_without_project
        );
    }
}

/// ADR-0020 §10's age: the largest whole unit of minutes, hours or days.
fn age(secs: i64) -> String {
    match secs {
        s if s >= 86_400 => format!("{}d", s / 86_400),
        s if s >= 3_600 => format!("{}h", s / 3_600),
        s => format!("{}m", s / 60),
    }
}

/// Stored and received text reaches the terminal: escape its control characters.
pub fn escape_controls(text: &str) -> String {
    text.chars()
        .fold(String::with_capacity(text.len()), |mut out, c| {
            if c.is_control() {
                let _ = write!(out, "{}", c.escape_default());
            } else {
                out.push(c);
            }
            out
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn age_uses_the_largest_whole_unit() {
        let ages: Vec<String> = [0, 59, 60, 3_599, 3_600, 86_399, 86_400, 200_000]
            .into_iter()
            .map(age)
            .collect();
        assert_eq!(ages, ["0m", "0m", "1m", "59m", "1h", "23h", "1d", "2d"]);
    }
}
