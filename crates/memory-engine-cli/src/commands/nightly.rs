//! `nightly` asks the running server for a run of the nightly job (#1289). Its report is shown
//! as `status` shows the last run. `nightly list` and `nightly show` read what the store keeps of
//! every run (#1365), and `nightly next` what waits (#1429), read-only, as `status` does.

use std::collections::BTreeMap;
use std::path::Path;

use anyhow::Context as _;
use memory_engine::CycleDelta;
use memory_engine::types::Timestamp;
use memory_engine::types::nightly::{
    Decision, KeptRun, NextProposal, NightlyTrigger, NoSummary, Proposal, ReportedDelta, RunLine,
    RunNames, RunReport, RunUnit, Waiting,
};
use reqwest::{Client, StatusCode, redirect};

use super::status::escape_controls;
use crate::output::{self, OutputFormat};

/// The owner's decisions on a run's proposals, by address (`<unit>/<position>`).
pub type Decisions = BTreeMap<String, Decision>;

/// The server's operator listener is on loopback only.
const HOST: &str = "127.0.0.1";

#[derive(clap::Args)]
pub struct NightlyArgs {
    /// Read what the store keeps instead of asking for a run
    #[command(subcommand)]
    review: Option<Review>,

    /// Report what a run would do and write nothing. No unit is kept, so a held proposal reads
    /// `dry/<position>` instead of `<unit>/<position>`
    #[arg(long)]
    dry_run: bool,

    /// The server's operator port on 127.0.0.1
    #[arg(long, env = "MEMORY_MCP_OPERATOR_PORT", default_value_t = 8098)]
    operator_port: u16,
}

/// What `nightly` reads from the store's file, with --db: read-only, without the lock, beside a
/// running server.
#[derive(clap::Subcommand)]
enum Review {
    /// List the runs the store keeps, newest first, each with its key and what its units hold
    List,
    /// Show one kept run by the key `list` prints, or one held proposal by its address
    /// `<unit>/<position>`, with the memories it names
    Show {
        /// A run's key, or a proposal's address `<unit>/<position>`
        what: String,
    },
    /// Show the next ten promotions to judge, of every kept run, with their memories: first
    /// what a session start was served last, then the most important
    Next,
    /// Apply one held proposal: asked of the running server, which checks it against the store
    /// as it is now
    Apply {
        /// The proposal's address `<unit>/<position>`, as `show` prints it
        #[arg(required_unless_present = "copies")]
        proposal: Option<String>,

        /// Apply every waiting retirement of an identical copy instead, one decision each
        #[arg(long, conflicts_with = "proposal")]
        copies: bool,
    },
    /// Refuse one held proposal: the same change is not held again
    Reject {
        /// The proposal's address `<unit>/<position>`
        proposal: String,
    },
    /// Undo one applied proposal, while what it wrote still stands as written
    Revert {
        /// The proposal's address `<unit>/<position>`
        proposal: String,
    },
}

/// A proposal's address, `<unit>/<position>`.
fn address(what: &str) -> anyhow::Result<(i64, usize)> {
    let wrong = || {
        format!(
            "a proposal's address is <unit>/<position>, two whole numbers: {}",
            escape_controls(what)
        )
    };
    let (unit, position) = what.split_once('/').with_context(wrong)?;
    Ok((
        unit.parse().ok().with_context(wrong)?,
        position.parse().ok().with_context(wrong)?,
    ))
}

/// Ask the server for a run or a decision, or read the store's kept runs for `list`, `show` and
/// `next`.
///
/// # Errors
///
/// No `--db`. As [`request`] for a run, [`decide`] for a decision and [`apply_copies`] for
/// `apply --copies`. For the others: `--dry-run`, a store that cannot be read or is at another
/// schema, an address that is none, or nothing kept at it.
pub async fn run(
    args: &NightlyArgs,
    db: Option<&Path>,
    format: OutputFormat,
) -> anyhow::Result<()> {
    let Some(review) = &args.review else {
        let db = db.context("a request to the server needs the key beside its store: give --db")?;
        return request(args, db, format).await;
    };
    anyhow::ensure!(
        !args.dry_run,
        "--dry-run goes with a run request, not with a subcommand"
    );
    let db = db.context("every `nightly` command needs the store: give --db")?;
    let (act, proposal) = match review {
        Review::Apply { proposal, .. } => match proposal {
            Some(proposal) => ("apply", proposal),
            None => return apply_copies(args, db, format).await,
        },
        Review::Reject { proposal } => ("reject", proposal),
        Review::Revert { proposal } => ("revert", proposal),
        Review::List => {
            crate::db::ensure_store_exists(db)?;
            return print_runs(&memory_engine::read_nightly_runs(db)?, format);
        }
        Review::Next => {
            crate::db::ensure_store_exists(db)?;
            return print_next(&memory_engine::read_nightly_next(db)?, format);
        }
        Review::Show { what } => {
            crate::db::ensure_store_exists(db)?;
            if !what.contains('/') {
                let kept = memory_engine::read_nightly_run(db, what)?
                    .with_context(|| format!("no kept run {}", escape_controls(what)))?;
                return print_kept(&kept, format);
            }
            let (unit, position) = address(what)?;
            let proposal = memory_engine::read_nightly_proposal(db, unit, position)?
                .with_context(|| format!("no proposal at {unit}/{position}"))?;
            return print_proposal(&proposal, format);
        }
    };
    let (unit, position) = address(proposal)?;
    decide(args, db, act, unit, position, format).await
}

/// `nightly next`: each proposal as `show` prints it, then when its memory was last shown and
/// how many wait.
fn print_next(waiting: &Waiting, format: OutputFormat) -> anyhow::Result<()> {
    if matches!(format, OutputFormat::Json) {
        return output::print_json(waiting);
    }
    let table = matches!(format, OutputFormat::Table);
    for NextProposal { proposal, shown_at } in &waiting.next {
        print_proposal(proposal, format)?;
        let shown = shown_at.map(Timestamp::to_utc_seconds);
        if table {
            let shown = shown.as_deref().unwrap_or("never");
            println!("  last shown to a session: {shown}");
        } else {
            println!("shown_at={}", shown.unwrap_or_default());
        }
    }
    let (promotions, copies) = (waiting.promotions, waiting.copies.len());
    if table {
        println!(
            "{} of {promotions} waiting promotions; {copies} identical copies wait{}",
            waiting.next.len(),
            if copies == 0 {
                ""
            } else {
                ": `nightly apply --copies` retires them"
            }
        );
    } else {
        println!("promotions={promotions}\ncopies={copies}");
    }
    Ok(())
}

/// `nightly list`: one line per kept run.
fn print_runs(lines: &[RunLine], format: OutputFormat) -> anyhow::Result<()> {
    match format {
        OutputFormat::Json => output::print_json(&lines)?,
        OutputFormat::Table if lines.is_empty() => println!("nightly job: no run kept"),
        OutputFormat::Table => {
            for line in lines {
                println!(
                    "{}: {} units, {} failed, {} held, {} observed",
                    escape_controls(&line.run),
                    line.units,
                    line.failed,
                    line.held,
                    line.observed
                );
                for decision in &line.decided {
                    println!("  {}", decided(decision));
                }
            }
        }
        OutputFormat::Plain => {
            for line in lines {
                println!(
                    "run={} units={} failed={} held={} observed={}",
                    escape_controls(&line.run),
                    line.units,
                    line.failed,
                    line.held,
                    line.observed
                );
                for decision in &line.decided {
                    println!(
                        "decision={}/{} run={} state={} at={}",
                        decision.unit,
                        decision.position,
                        escape_controls(&line.run),
                        decision.state(),
                        decided_at(decision).to_utc_seconds()
                    );
                }
            }
        }
    }
    Ok(())
}

/// `nightly show <run>`: the last run as `status` prints it; an older one without the trigger,
/// the end and the waiting count, which the store keeps for the last run only.
fn print_kept(kept: &KeptRun, format: OutputFormat) -> anyhow::Result<()> {
    if matches!(format, OutputFormat::Json) {
        return output::print_json(kept);
    }
    if let Some(last) = &kept.last {
        let report = RunReport {
            run: last.clone(),
            units: kept.units.clone(),
            names: kept.names.clone(),
        };
        // Plain names the run by its key, which `show` takes back; `status` prints its start.
        if matches!(format, OutputFormat::Plain) {
            print_plain(&report, &kept.run, &kept.decided);
        } else {
            print_table(&report, false, &kept.decided);
        }
        return Ok(());
    }
    let failed = kept
        .units
        .iter()
        .filter(|unit| unit.record.failed.is_some())
        .count();
    if matches!(format, OutputFormat::Table) {
        println!(
            "nightly job: run {}; {} units, {failed} failed",
            escape_controls(&kept.run),
            kept.units.len()
        );
        print_units(&kept.units, &kept.names, &kept.decided);
    } else {
        println!("nightly.run={}", escape_controls(&kept.run));
        println!("nightly.units={}", kept.units.len());
        println!("nightly.failed={failed}");
        print_plain_units(&kept.units, &kept.names, &kept.decided);
    }
    Ok(())
}

/// When a decision took its present state: its revert, else the decision itself.
fn decided_at(decision: &Decision) -> Timestamp {
    decision.reverted_at.unwrap_or(decision.decided_at)
}

/// A decision in one line: `applied 17/1 (<at>)`, `rejected …`, or
/// `reverted 17/1 (<at>, applied <at>)`.
fn decided(decision: &Decision) -> String {
    let address = format!("{}/{}", decision.unit, decision.position);
    let at = decided_at(decision).to_utc_seconds();
    match decision.reverted_at {
        None => format!("{} {address} ({at})", decision.state()),
        Some(_) => format!(
            "reverted {address} ({at}, applied {})",
            decision.decided_at.to_utc_seconds()
        ),
    }
}

/// `nightly show <unit>/<position>`: the proposal, then each memory it names.
fn print_proposal(proposal: &Proposal, format: OutputFormat) -> anyhow::Result<()> {
    let address = format!("{}/{}", proposal.unit, proposal.position);
    match format {
        OutputFormat::Json => output::print_json(proposal)?,
        OutputFormat::Table => {
            match &proposal.decision {
                None => println!("held {address}: {}", self::proposal(&proposal.held)),
                Some(decision) => {
                    println!("{}: {}", decided(decision), self::proposal(&proposal.held));
                }
            }
            for memory in &proposal.memories {
                match &memory.found {
                    None => println!("  #{} [erased]", memory.id),
                    Some(found) => println!(
                        "  #{} [{}, {}, {}] {}",
                        memory.id,
                        escape_controls(&found.kind),
                        escape_controls(&found.home),
                        if found.active { "active" } else { "gone" },
                        escape_controls(&found.content)
                    ),
                }
            }
        }
        OutputFormat::Plain => {
            println!("proposal={address}");
            println!("change={}", self::proposal(&proposal.held));
            if let Some(decision) = &proposal.decision {
                println!(
                    "decision={} {}",
                    decision.state(),
                    decided_at(decision).to_utc_seconds()
                );
            }
            for (n, memory) in proposal.memories.iter().enumerate() {
                let key = format!("memory.{n}");
                println!("{key}.id={}", memory.id);
                let Some(found) = &memory.found else {
                    println!("{key}.state=erased");
                    continue;
                };
                println!(
                    "{key}.state={}",
                    if found.active { "active" } else { "gone" }
                );
                println!("{key}.kind={}", escape_controls(&found.kind));
                println!("{key}.home={}", escape_controls(&found.home));
                println!("{key}.content={}", escape_controls(&found.content));
            }
        }
    }
    Ok(())
}

/// Ask the server on this host to apply, reject or revert the proposal at `unit`/`position`
/// (#1396), and print its decision. Opens no store and takes no lock.
///
/// # Errors
///
/// The key beside `db` cannot be read, or as [`Operator::ask`]; a refusal's sentence is the
/// error.
async fn decide(
    args: &NightlyArgs,
    db: &Path,
    act: &str,
    unit: i64,
    position: usize,
    format: OutputFormat,
) -> anyhow::Result<()> {
    let decision = Operator::new(args, db)?
        .ask(act, unit, position)
        .await?
        .map_err(anyhow::Error::msg)?;
    match format {
        OutputFormat::Json => output::print_json(&decision)?,
        OutputFormat::Table => println!("{}", decided(&decision)),
        OutputFormat::Plain => println!(
            "decision={}/{} state={} at={}",
            decision.unit,
            decision.position,
            decision.state(),
            decided_at(&decision).to_utc_seconds()
        ),
    }
    Ok(())
}

/// `nightly apply --copies` (#1429): ask the server to apply each waiting retirement of an
/// identical copy, as `apply` asks for one, and print how many it applied and each one it
/// refused. The server checks each against the store at that moment.
///
/// # Errors
///
/// The store cannot be read, the key beside it neither, or as [`Operator::ask`]. The error then
/// says how many were applied before it: those stay, and the same command goes on.
async fn apply_copies(args: &NightlyArgs, db: &Path, format: OutputFormat) -> anyhow::Result<()> {
    crate::db::ensure_store_exists(db)?;
    let copies = memory_engine::read_nightly_next(db)?.copies;
    let server = Operator::new(args, db)?;
    let mut applied = Vec::new();
    let mut refused = Vec::new();
    for (done, &(unit, position)) in copies.iter().enumerate() {
        let answer = server.ask("apply", unit, position).await.with_context(|| {
            format!(
                "stopped at {unit}/{position}: {} applied, {} refused, {} not decided; run the \
                 same command to go on",
                applied.len(),
                refused.len(),
                copies.len() - done
            )
        })?;
        match answer {
            Ok(decision) => applied.push(decision),
            Err(why) => refused.push((format!("{unit}/{position}"), why)),
        }
    }
    match format {
        OutputFormat::Json => output::print_json(&serde_json::json!({
            "applied": applied,
            "refused": refused.into_iter().collect::<BTreeMap<_, _>>(),
        }))?,
        OutputFormat::Table => {
            for (address, why) in &refused {
                println!("refused {address}: {why}");
            }
            println!("{} applied, {} refused", applied.len(), refused.len());
        }
        OutputFormat::Plain => {
            for (address, why) in &refused {
                println!("refused.{address}={why}");
            }
            println!("applied={}\nrefused={}", applied.len(), refused.len());
        }
    }
    Ok(())
}

/// The running server's operator listener, asked for decisions.
struct Operator {
    client: Client,
    port: u16,
    key: String,
}

impl Operator {
    fn new(args: &NightlyArgs, db: &Path) -> anyhow::Result<Self> {
        Ok(Self {
            key: operator_key(db)?,
            port: args.operator_port,
            client: Client::builder()
                .no_proxy()
                .redirect(redirect::Policy::none())
                .build()?,
        })
    }

    /// Ask for `act` on the proposal at `unit`/`position`: the decision, or the sentence the
    /// server refuses it with.
    ///
    /// # Errors
    ///
    /// No server answers, it refuses the key, there is no such proposal, or it answers anything
    /// but a decision or a refusal.
    async fn ask(
        &self,
        act: &str,
        unit: i64,
        position: usize,
    ) -> anyhow::Result<Result<Decision, String>> {
        let port = self.port;
        let answer = self
            .client
            .post(format!(
                "http://{HOST}:{port}/nightly/{act}/{unit}/{position}"
            ))
            .bearer_auth(&self.key)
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
            StatusCode::NOT_FOUND => anyhow::bail!("no proposal at {unit}/{position}"),
            StatusCode::UNAUTHORIZED => anyhow::bail!(
                "the server refused the operator key: is --db the store of the server on {HOST}:{port}?"
            ),
            // A refusal answers with its sentence, any other failure with the class of its error.
            status => match answer.text().await.unwrap_or_default().trim() {
                "" => anyhow::bail!("the server answered {status}"),
                said if status == StatusCode::CONFLICT => return Ok(Err(escape_controls(said))),
                said => anyhow::bail!("the server answered {status}: {}", escape_controls(said)),
            },
        }
        serde_json::from_slice(&answer.bytes().await?)
            .context("the server's answer is not a decision")
            .map(Ok)
    }
}

/// The key the running server published beside `db` (#1396). Only the server's user reads it.
fn operator_key(db: &Path) -> anyhow::Result<String> {
    let path = memory_engine::operator_key_path(db)?;
    let key = std::fs::read_to_string(&path).with_context(|| {
        format!(
            "cannot read the operator key {}: is the nightly job on, and is this the server's user?",
            path.display()
        )
    })?;
    Ok(key.trim().to_owned())
}

/// Ask the server on this host for a run and print its report. Opens no store and takes no lock.
/// Waits as long as the run takes: a first night is long.
///
/// # Errors
///
/// The key beside `db` cannot be read, no server answers, it refuses the key, a run is in
/// progress, or the server answers anything but a report.
async fn request(args: &NightlyArgs, db: &Path, format: OutputFormat) -> anyhow::Result<()> {
    let port = args.operator_port;
    let key = operator_key(db)?;
    let route = if args.dry_run { "dry-run" } else { "run" };
    // Neither a proxy nor a redirect may carry the call off this host.
    let client = Client::builder()
        .no_proxy()
        .redirect(redirect::Policy::none())
        .build()?;
    let answer = client
        .post(format!("http://{HOST}:{port}/nightly/{route}"))
        .bearer_auth(key)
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
        StatusCode::UNAUTHORIZED => anyhow::bail!(
            "the server refused the operator key: is --db the store of the server on {HOST}:{port}?"
        ),
        // A failed run answers with the class of its error.
        status => match answer.text().await.unwrap_or_default().trim() {
            "" => anyhow::bail!("the server answered {status}"),
            class => anyhow::bail!("the server answered {status}: {}", escape_controls(class)),
        },
    }
    let report: RunReport = serde_json::from_slice(&answer.bytes().await?)
        .context("the server's answer is not a run report")?;
    // A run just made has no decision yet.
    print(Some(&report), args.dry_run, format, &Decisions::new())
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
    decided: &Decisions,
) -> anyhow::Result<()> {
    match (format, report) {
        (OutputFormat::Json, _) => output::print_json(&report)?,
        (OutputFormat::Table, None) => println!("nightly job: never ran"),
        (OutputFormat::Table, Some(report)) => print_table(report, dry_run, decided),
        (OutputFormat::Plain, None) => println!("nightly.run="),
        (OutputFormat::Plain, Some(report)) => {
            print_plain(report, &report.run.run.to_rfc3339(), decided);
        }
    }
    Ok(())
}

fn print_table(report: &RunReport, dry_run: bool, decided: &Decisions) {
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
    print_units(&report.units, &report.names, decided);
}

/// A unit's proposals with the owner's decision on each: `held` counts what still waits.
fn decisions_of<'a>(unit: &RunUnit, decided: &'a Decisions) -> Vec<Option<&'a Decision>> {
    let id = unit.id.map(|id| id.to_string());
    (0..unit.record.held.len())
        .map(|position| decided.get(&format!("{}/{position}", id.as_deref()?)))
        .collect()
}

/// One line per unit, then its held proposals and its segments without a summary.
fn print_units(units: &[RunUnit], names: &RunNames, decided: &Decisions) {
    for unit in units {
        let record = &unit.record;
        let home = home_path(names, record.home).unwrap_or_else(|| format!("home {}", record.home));
        if let Some(class) = &record.failed {
            println!("  {home}: failed: {}", escape_controls(class));
            continue;
        }
        let decisions = decisions_of(unit, decided);
        println!(
            "  {home}: {} read, {} applied, {} held, {} refused, {} observed{}{}",
            record.read.len(),
            record.applied.len(),
            decisions.iter().filter(|d| d.is_none()).count(),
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
        for (position, (held, decision)) in record.held.iter().zip(&decisions).enumerate() {
            match decision {
                None => println!("    held {id}/{position}: {}", proposal(held)),
                Some(decision) => println!("    {}: {}", self::decided(decision), proposal(held)),
            }
        }
        for &(segment, how) in &record.no_summary {
            let how = match how {
                NoSummary::WentOn => "ended with no final message",
                NoSummary::Error => "ended on an error",
            };
            println!("    no summary: {}: {how}", segment_name(names, segment));
        }
    }
}

fn print_plain(report: &RunReport, name: &str, decided: &Decisions) {
    let run = &report.run;
    let (marked, failed) = totals(report);
    println!("nightly.run={}", escape_controls(name));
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
    print_plain_units(&report.units, &report.names, decided);
}

/// The `nightly.unit.<n>.*` lines of each unit.
fn print_plain_units(units: &[RunUnit], names: &RunNames, decided: &Decisions) {
    for (n, unit) in units.iter().enumerate() {
        let record = &unit.record;
        let key = format!("nightly.unit.{n}");
        let id = unit.id.map(|id| id.to_string()).unwrap_or_default();
        println!("{key}.id={id}");
        println!("{key}.home={}", record.home);
        let path = home_path(names, record.home).unwrap_or_default();
        println!("{key}.home_path={path}");
        println!("{key}.read={}", record.read.len());
        println!("{key}.applied={}", record.applied.len());
        let decisions = decisions_of(unit, decided);
        let waiting = decisions.iter().filter(|d| d.is_none()).count();
        println!("{key}.held={waiting}");
        println!("{key}.refused={}", record.refused.len());
        println!("{key}.observed={}", record.observed_total);
        println!("{key}.more={}", record.more);
        println!("{key}.pairs_complete={}", record.pairs_complete);
        let class = record.failed.as_deref().map(escape_controls);
        println!("{key}.failed={}", class.unwrap_or_default());
        for (position, (held, decision)) in record.held.iter().zip(&decisions).enumerate() {
            // A decided proposal is under its state, with the time it took it.
            let state = decision.map_or("held", Decision::state);
            println!("{key}.{state}.{position}={}", proposal(held));
            if let Some(decision) = decision {
                let at = decided_at(decision).to_utc_seconds();
                println!("{key}.{state}.{position}.at={at}");
            }
        }
        for &(segment, how) in &record.no_summary {
            let how = match how {
                NoSummary::WentOn => "went_on",
                NoSummary::Error => "error",
            };
            let name = segment_name(names, segment);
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
