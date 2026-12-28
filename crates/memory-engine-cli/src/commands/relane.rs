//! `relane`: correct the lane of captured events (#1215, ADR-0021 section 12).
//!
//! It appends one maintenance record naming the events, the new lane or none, the reason and
//! the actor, and changes no captured event. It writes the store, so it takes the store lock
//! and refuses while the server runs; the lock covers the whole check and the append.

use std::path::Path;

use memory_engine::Relaned;

use crate::db::{load_denylist, open_engine_writable_or_event_log};
use crate::output::OutputFormat;

#[derive(clap::Args)]
pub struct RelaneArgs {
    /// The machine that captured the events, a lowercase DNS label
    #[arg(long)]
    machine: String,
    /// A captured event, by the delivery ID its machine gave it; repeat it for a batch, which
    /// is corrected whole or not at all
    #[arg(long = "event-id", required = true)]
    event_id: Vec<String>,
    #[command(flatten)]
    lane: Lane,
    /// Why the lane was wrong, kept in the record (redacted like any stored text)
    #[arg(long)]
    reason: String,
    /// Who corrects it, kept in the record as the operator's own label
    #[arg(long)]
    actor: String,
}

#[derive(clap::Args)]
#[group(required = true, multiple = false)]
struct Lane {
    /// The lane the events should have: a slug, or a provisional label such as '~ stage 2'
    #[arg(long, allow_hyphen_values = true)]
    lane: Option<String>,
    /// The events should have no lane
    #[arg(long)]
    no_lane: bool,
}

pub async fn run(db: &Path, args: &RelaneArgs, format: OutputFormat) -> anyhow::Result<()> {
    let denylist = load_denylist()?;
    let (mut engine, event_only) = open_engine_writable_or_event_log(db, false, Some(denylist))?;
    let outcome = engine
        .relane(
            &args.machine,
            &args.event_id,
            args.lane.lane.as_deref(),
            &args.reason,
            &args.actor,
        )
        .await;
    // A snapshot sidecar mirrors the vector index, which a correction never changes: none is
    // written for a no-op, nor at the fallback dimension of an event-only store.
    let closed = match &outcome {
        Ok(Relaned::Appended { .. }) if !event_only => engine.close().await.map(|_| ()),
        _ => Ok(()),
    };
    // The record is committed whatever close does: say so before its error.
    let outcome = outcome?;
    let (record, events) = match outcome {
        Relaned::Appended { record, events } => (Some(record), events),
        Relaned::Unchanged { events } => (None, events),
    };
    match format {
        OutputFormat::Json => crate::output::print_json(&serde_json::json!({
            "appended": record.is_some(),
            "record": record,
            "events": events,
        }))?,
        OutputFormat::Table => match record {
            Some(record) => println!("relaned {events} event(s): record {record}"),
            None => println!("unchanged: {events} event(s) already have that lane"),
        },
        OutputFormat::Plain => {
            println!("appended={}", record.is_some());
            if let Some(record) = record {
                println!("record={record}");
            }
            println!("events={events}");
        }
    }
    if let Err(e) = closed {
        anyhow::bail!("the correction is committed; closing the store then failed: {e}");
    }
    Ok(())
}
