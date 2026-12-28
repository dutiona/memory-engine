//! `consolidate` — run a dream cycle with a selectable backend (#554).
//!
//! This is the seam the efficiency×quality benchmark drives by subprocess: it opens
//! the database writable, runs the chosen consolidation backend through the #209
//! caller-write guard (`run_dream_cycle_guarded`), applies the resulting report, and
//! prints a machine-readable result (deltas, wall time, and — for the LLM backend —
//! the call/token counts).
//!
//! It is for embedded stores: a store the memory service has written is refused (#1277).
//!
//! - `--backend dream-cycle` (default): the shipped pure-Rust `DefaultDreamCycle`.
//! - `--backend llm`: an `LlmDreamCycle` driven by an HTTP `DeltaProposer` (Ollama
//!   `/api/generate`) plus an HTTP embedder (the backend embeds its own summaries).

use std::path::Path;
use std::time::Instant;

use anyhow::Context;
use clap::ValueEnum;
use memory_engine::redact::ScrubbingProposer;
use memory_engine::{
    CycleOutcome, DefaultDreamCycle, DreamCycle, LlmDreamCycle, MemoryEngine, SkipReason,
};
use memory_engine_embed::{HttpDeltaProposer, ProposerStats};

use crate::commands::embedding_args::EmbeddingArgs;
use crate::db::{
    ensure_store_exists, load_denylist, lock_store, open_locked, open_locked_with_embedder,
    written_by_the_service,
};
use crate::output::OutputFormat;

/// Upper bound on #209 drain retries. `consolidate` is a manual force-consolidate, so a
/// deferral from a stale caller-write cursor should be drained (the first guarded call
/// advances the cursor; the next runs). Bounded so a genuinely concurrent writer cannot
/// spin forever — after this many deferrals we report the skip honestly.
const MAX_DRAIN_ATTEMPTS: u32 = 8;

/// Run a cycle through the #209 guard, draining transient caller-write deferrals.
async fn run_with_drain(
    engine: &MemoryEngine,
    cycle: &dyn DreamCycle,
) -> anyhow::Result<CycleOutcome> {
    let mut outcome = engine.run_dream_cycle_guarded(cycle).await?;
    let mut attempts = 1;
    while attempts < MAX_DRAIN_ATTEMPTS {
        match outcome {
            CycleOutcome::Skipped(SkipReason::CallerWroteFacts { .. }) => {
                outcome = engine.run_dream_cycle_guarded(cycle).await?;
                attempts += 1;
            }
            _ => break,
        }
    }
    Ok(outcome)
}

/// Which consolidation backend to run.
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum BackendArg {
    /// The shipped deterministic, zero-LLM `DefaultDreamCycle`.
    DreamCycle,
    /// An LLM backend: an HTTP `DeltaProposer` + HTTP embedder.
    Llm,
}

#[derive(clap::Args)]
pub struct ConsolidateArgs {
    /// Consolidation backend to run.
    #[arg(long, value_enum, default_value = "dream-cycle")]
    backend: BackendArg,

    /// LLM `/api/generate` URL (required for `--backend llm`).
    #[arg(long)]
    llm_url: Option<String>,

    /// LLM model name, e.g. `gemma4:26b` (required for `--backend llm`).
    #[arg(long)]
    llm_model: Option<String>,

    /// Embedding provider config — the LLM backend embeds its own summaries via this
    /// (shared with query/ingest; #619). `--embed-url` + `--embed-model` are required for
    /// `--backend llm`. Summaries are documents → embedded with `embed`, not `embed_query`.
    #[command(flatten)]
    embed: EmbeddingArgs,

    /// HTTP timeout (seconds) for the LLM `/api/generate` calls (the embedder uses
    /// `--embed-timeout`).
    #[arg(long, default_value_t = 120)]
    timeout_secs: u64,
}

/// Require an arg that is mandatory for the LLM backend, naming it in the error.
fn require<'a>(value: Option<&'a String>, flag: &str) -> anyhow::Result<&'a str> {
    value
        .map(String::as_str)
        .with_context(|| format!("--backend llm requires {flag}"))
}

/// Build the LLM backend's proposer, run it with the summary `embedder` the open checked through
/// the #209 guard and return the run's result with the proposer's token stats. Setup errors (a
/// client build) are `Err`; the run's own error is in the inner result.
async fn run_llm(
    engine: &MemoryEngine,
    args: &ConsolidateArgs,
    embedder: memory_engine_embed::HttpEmbeddingProvider,
    denylist: Vec<String>,
) -> anyhow::Result<(anyhow::Result<CycleOutcome>, ProposerStats)> {
    let llm_url = require(args.llm_url.as_ref(), "--llm-url")?.to_owned();
    let llm_model = require(args.llm_model.as_ref(), "--llm-model")?.to_owned();
    let timeout_secs = args.timeout_secs;

    // Both the proposer and the embedder own a `reqwest::blocking::Client`.
    // Building one spins up a temporary tokio runtime and then DROPS it; doing
    // that on the `#[tokio::main]` executor thread panics ("cannot drop a
    // runtime in a context where blocking is not allowed"). Build the proposer on a
    // blocking thread, and drop both there after the run. An embedder that has sent no
    // request (a failed proposer build) may drop here, on the executor, as in `query`.
    let embedder = std::sync::Arc::new(embedder);
    let proposer = std::sync::Arc::new(
        tokio::task::spawn_blocking(move || {
            HttpDeltaProposer::new(llm_url, llm_model, None, timeout_secs)
        })
        .await
        .map_err(|e| anyhow::anyhow!("join error building proposer: {e}"))??,
    );
    // #1024: the cycle embeds its proposer's summaries, so they are scrubbed first.
    let cycle = LlmDreamCycle::new(
        std::sync::Arc::new(ScrubbingProposer(
            std::sync::Arc::clone(&proposer) as _,
            denylist,
        )),
        std::sync::Arc::clone(&embedder) as std::sync::Arc<dyn memory_engine::EmbeddingProvider>,
    );
    let result = run_with_drain(engine, &cycle).await;
    // Snapshot token counters AFTER the run (a failed run still burned LLM
    // calls — fail-loud accounting). `stats()` reads the live atomics.
    let stats = proposer.stats();
    // Drop every blocking-client owner — the cycle plus our retained handles —
    // on a blocking thread, for the same runtime-drop reason as construction.
    tokio::task::spawn_blocking(move || drop((cycle, proposer, embedder)))
        .await
        .map_err(|e| anyhow::anyhow!("join error dropping LLM backend: {e}"))?;
    Ok((result, stats))
}

pub async fn run(db: &Path, args: &ConsolidateArgs, format: OutputFormat) -> anyhow::Result<()> {
    ensure_store_exists(db)?;
    let denylist = load_denylist()?;
    let lock = lock_store(db)?;
    // ADR-0022 §3 and §4.
    anyhow::ensure!(
        !written_by_the_service(db)?,
        "this store belongs to the memory service: `consolidate` works across the whole store, and \
         would mix the memories of different projects and retire some without review. The \
         service's own nightly job, dutiona/memory-engine#1123, will do it one project at a time"
    );
    // The LLM backend's summary embedder is built before the open, which declares its identity:
    // the apply would refuse a foreign embedder's summaries (#1062), so a store that records
    // another identity is refused read-only, before it migrates and before the LLM is called
    // (#1132). A store with no identity yet accepts it and is refused by the apply (#613).
    let (mut engine, embedder) = match args.backend {
        BackendArg::DreamCycle => (open_locked(db, lock, Some(denylist.clone()))?, None),
        BackendArg::Llm => {
            require(args.llm_url.as_ref(), "--llm-url")?;
            require(args.llm_model.as_ref(), "--llm-model")?;
            let (engine, embedder) =
                open_locked_with_embedder(db, lock, None, &args.embed, Some(denylist.clone()))
                    .await?;
            (engine, Some(embedder))
        }
    };
    let start = Instant::now();

    // Run the selected backend through the #209 guard (draining deferrals). The LLM
    // backend's proposer + embedder are borrowed by the cycle, so build them in a scope
    // that outlives the run; the proposer's token stats are captured regardless of
    // outcome (a failed run still burned LLM calls — fail-loud accounting). Setup errors
    // (missing flags, client build) fail BEFORE any JSON; the consolidate work's own
    // errors (cycle run + apply) are reported IN the JSON below.
    // The open above chose the backend: an embedder means the LLM backend.
    let (run_result, llm_stats): (anyhow::Result<CycleOutcome>, Option<_>) = match embedder {
        None => {
            let cycle = DefaultDreamCycle::with_defaults();
            (run_with_drain(&engine, &cycle).await, None)
        }
        Some(embedder) => {
            let (result, stats) = run_llm(&engine, args, embedder, denylist).await?;
            (result, Some(stats))
        }
    };

    // Resolve the outcome. Any error during the consolidate step (cycle run OR apply) is
    // reported IN the JSON (outcome "failed" + error) AND as a non-zero exit — so the
    // benchmark's machine-readable contract holds while the run still fails loud (never a
    // fake 0).
    let mut outcome_label = "skipped";
    let mut applied = serde_json::Value::Null;
    let mut skip_reason = serde_json::Value::Null;
    let mut error_json = serde_json::Value::Null;
    let mut failed = false;
    match run_result {
        Ok(CycleOutcome::Ran(report)) => match engine.apply_cycle_report(&report).await {
            Ok(result) => {
                outcome_label = "ran";
                applied = serde_json::to_value(&result)?;
            }
            Err(e) => {
                outcome_label = "failed";
                error_json = serde_json::Value::String(format!("{e:#}"));
                failed = true;
            }
        },
        Ok(CycleOutcome::Skipped(reason)) => skip_reason = serde_json::to_value(reason)?,
        Err(e) => {
            outcome_label = "failed";
            error_json = serde_json::Value::String(format!("{e:#}"));
            failed = true;
        }
    }
    let elapsed_ms = u64::try_from(start.elapsed().as_millis()).unwrap_or(u64::MAX);

    let backend_label = match args.backend {
        BackendArg::DreamCycle => "dream-cycle",
        BackendArg::Llm => "llm",
    };
    let llm_json = llm_stats.map_or(serde_json::Value::Null, |s| {
        serde_json::json!({
            "llm_calls": s.llm_calls,
            "eval_count": s.eval_count,
            "prompt_eval_count": s.prompt_eval_count,
        })
    });
    let report = serde_json::json!({
        "backend": backend_label,
        "outcome": outcome_label,
        "skip_reason": skip_reason,
        "applied": applied,
        "error": error_json,
        "elapsed_ms": elapsed_ms,
        "llm": llm_json,
    });

    match format {
        OutputFormat::Json | OutputFormat::Plain => crate::output::print_json(&report)?,
        OutputFormat::Table => {
            eprintln!("backend={backend_label} outcome={outcome_label} elapsed_ms={elapsed_ms}");
            if let Some(applied) = report.get("applied").filter(|v| !v.is_null()) {
                eprintln!("applied: {applied}");
            }
        }
    }

    // Fail loud AFTER emitting the JSON: the report (with outcome "failed" + error) is
    // on stdout for the harness, and a non-zero exit signals the run is invalid.
    if failed {
        anyhow::bail!("consolidate: the consolidation step failed (see JSON `error` field)");
    }
    // Success path only: flush the sidecar snapshot before the engine drops (#728 review C).
    engine.close().await?;
    Ok(())
}
