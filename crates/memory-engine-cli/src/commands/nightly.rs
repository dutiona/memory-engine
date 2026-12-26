//! `nightly` asks the running server for a run of the nightly job (#1289). Its report is shown
//! as `status` shows the last run.

use anyhow::Context as _;
use memory_engine::CycleDelta;
use memory_engine::types::Timestamp;
use memory_engine::types::nightly::{
    NightlyTrigger, NoSummary, ReportedDelta, RunNames, RunReport,
};
use reqwest::{Client, StatusCode, redirect};

use super::status::escape_controls;
use crate::output::{self, OutputFormat};

/// The server's operator listener is on loopback only.
const HOST: &str = "127.0.0.1";

#[derive(clap::Args)]
pub struct NightlyArgs {
    /// Report what a run would do and write nothing. No unit is kept, so a held proposal reads
    /// `dry/<position>` instead of `<unit>/<position>`
    #[arg(long)]
    dry_run: bool,

    /// The server's operator port on 127.0.0.1
    #[arg(long, env = "MEMORY_MCP_OPERATOR_PORT", default_value_t = 8098)]
    operator_port: u16,
}

/// Ask the server on this host for a run and print its report. Opens no store and takes no lock.
/// Waits as long as the run takes: a first night is long.
///
/// # Errors
///
/// No server answers, a run is in progress, or the server answers anything but a report.
pub async fn run(args: &NightlyArgs, format: OutputFormat) -> anyhow::Result<()> {
    let port = args.operator_port;
    let route = if args.dry_run { "dry-run" } else { "run" };
    // Neither a proxy nor a redirect may carry the call off this host.
    let client = Client::builder()
        .no_proxy()
        .redirect(redirect::Policy::none())
        .build()?;
    let answer = client
        .post(format!("http://{HOST}:{port}/nightly/{route}"))
        .send()
        .await
        .map_err(|error| {
            if error.is_connect() {
                anyhow::anyhow!("no server answers on {HOST}:{port}: is the nightly job on?")
            } else {
                error.into()
            }
        })?;
    match answer.status() {
        StatusCode::OK => {}
        StatusCode::CONFLICT => anyhow::bail!("a run is already in progress"),
        // A failed run answers with the class of its error.
        status => match answer.text().await.unwrap_or_default().trim() {
            "" => anyhow::bail!("the server answered {status}"),
            class => anyhow::bail!("the server answered {status}: {}", escape_controls(class)),
        },
    }
    let report: RunReport = serde_json::from_slice(&answer.bytes().await?)
        .context("the server's answer is not a run report")?;
    print(Some(&report), args.dry_run, format)
}

/// Print a run, or that there was none. As JSON it is the report itself, which `status` puts in
/// its own object.
///
/// # Errors
///
/// Writing the JSON fails.
pub fn print(
    report: Option<&RunReport>,
    dry_run: bool,
    format: OutputFormat,
) -> anyhow::Result<()> {
    match (format, report) {
        (OutputFormat::Json, _) => output::print_json(&report)?,
        (OutputFormat::Table, None) => println!("nightly job: never ran"),
        (OutputFormat::Table, Some(report)) => print_table(report, dry_run),
        (OutputFormat::Plain, None) => println!("nightly.run="),
        (OutputFormat::Plain, Some(report)) => print_plain(report),
    }
    Ok(())
}

fn print_table(report: &RunReport, dry_run: bool) {
    let run = &report.run;
    let started = run.run.to_utc_seconds();
    let ended = run.ended_at.map_or_else(
        || "did not finish".to_owned(),
        |ended| {
            let ended = ended.to_utc_seconds();
            // The date is said once when both fall on one day.
            let time = ended
                .split_once('T')
                .filter(|(date, _)| started.starts_with(date))
                .map_or(ended.as_str(), |(_, time)| time);
            format!("ended {time}")
        },
    );
    let (marked, failed) = totals(report);
    println!(
        "nightly job: {} run {started} ({}), {ended}; {marked} segments {}, {} waiting; \
         {} units, {failed} failed",
        if dry_run { "dry" } else { "last" },
        trigger(run.trigger),
        // A dry run marks nothing.
        if dry_run { "to mark" } else { "marked" },
        run.waiting,
        report.units.len(),
    );
    for unit in &report.units {
        let record = &unit.record;
        let home = home_path(&report.names, record.home)
            .unwrap_or_else(|| format!("home {}", record.home));
        if let Some(class) = &record.failed {
            println!("  {home}: failed: {}", escape_controls(class));
            continue;
        }
        println!(
            "  {home}: {} read, {} applied, {} held, {} refused, {} observed{}{}",
            record.read.len(),
            record.applied.len(),
            record.held.len(),
            record.refused.len(),
            record.observed_total,
            if record.more { "; more to read" } else { "" },
            if record.pairs_complete {
                ""
            } else {
                "; near pairs not all listed"
            },
        );
        let id = unit
            .id
            .map_or_else(|| "dry".to_owned(), |id| id.to_string());
        for (position, held) in record.held.iter().enumerate() {
            println!("    held {id}/{position}: {}", proposal(held));
        }
        for &(segment, how) in &record.no_summary {
            let how = match how {
                NoSummary::WentOn => "ended with no final message",
                NoSummary::Error => "ended on an error",
            };
            println!(
                "    no summary: {}: {how}",
                segment_name(&report.names, segment)
            );
        }
    }
}

fn print_plain(report: &RunReport) {
    let run = &report.run;
    let (marked, failed) = totals(report);
    println!("nightly.run={}", run.run.to_rfc3339());
    println!("nightly.trigger={}", trigger(run.trigger));
    println!(
        "nightly.ended_at={}",
        run.ended_at
            .as_ref()
            .map(Timestamp::to_rfc3339)
            .unwrap_or_default()
    );
    println!("nightly.segments={marked}");
    println!("nightly.waiting={}", run.waiting);
    println!("nightly.units={}", report.units.len());
    println!("nightly.failed={failed}");
    for (n, unit) in report.units.iter().enumerate() {
        let record = &unit.record;
        let key = format!("nightly.unit.{n}");
        let id = unit.id.map(|id| id.to_string()).unwrap_or_default();
        println!("{key}.id={id}");
        println!("{key}.home={}", record.home);
        let path = home_path(&report.names, record.home).unwrap_or_default();
        println!("{key}.home_path={path}");
        println!("{key}.read={}", record.read.len());
        println!("{key}.applied={}", record.applied.len());
        println!("{key}.held={}", record.held.len());
        println!("{key}.refused={}", record.refused.len());
        println!("{key}.observed={}", record.observed_total);
        println!("{key}.more={}", record.more);
        println!("{key}.pairs_complete={}", record.pairs_complete);
        let class = record.failed.as_deref().map(escape_controls);
        println!("{key}.failed={}", class.unwrap_or_default());
        for (position, held) in record.held.iter().enumerate() {
            println!("{key}.held.{position}={}", proposal(held));
        }
        for &(segment, how) in &record.no_summary {
            let how = match how {
                NoSummary::WentOn => "went_on",
                NoSummary::Error => "error",
            };
            let name = segment_name(&report.names, segment);
            println!("{key}.no_summary.{segment}={name}: {how}");
        }
    }
}

/// The scope path of the Home `id`, when the report names it.
fn home_path(names: &RunNames, id: i64) -> Option<String> {
    names.homes.get(&id).map(|path| escape_controls(path))
}

/// The session and number of the segment `id`, or its row ID when the report does not name it.
fn segment_name(names: &RunNames, id: i64) -> String {
    names.segments.get(&id).map_or_else(
        || format!("segment row {id}"),
        |name| {
            format!(
                "session {} on {}, segment {}",
                escape_controls(&name.session_id),
                escape_controls(&name.machine),
                name.number
            )
        },
    )
}

/// The segments the run's units marked, and how many of the units failed.
fn totals(report: &RunReport) -> (usize, usize) {
    let records = report.units.iter().map(|unit| &unit.record);
    let marked = records.clone().map(|record| record.segments.len()).sum();
    let failed = records.filter(|record| record.failed.is_some()).count();
    (marked, failed)
}

const fn trigger(trigger: NightlyTrigger) -> &'static str {
    match trigger {
        NightlyTrigger::Schedule => "schedule",
        NightlyTrigger::Request => "request",
    }
}

/// What a held delta would do, and its ground.
fn proposal(held: &ReportedDelta) -> String {
    let change = match &held.delta {
        CycleDelta::Promote { fact_id, .. } => format!("promote memory {fact_id}"),
        CycleDelta::Supersede { old_id, new_id } => {
            format!("retire memory {old_id} for memory {new_id}")
        }
        // A night holds nothing else.
        _ => "another change".to_owned(),
    };
    format!("{change}: {}", escape_controls(&held.ground))
}
