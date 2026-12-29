//! A store that holds captured events and no fact records no embedding dimension (#1229). The
//! commands that need no vector (`erase`, `stats`, `dump`) open it anyway, at a runtime dimension
//! that is never recorded; the ones that do need one keep refusing it, and say why.

use std::path::{Path, PathBuf};

use assert_cmd::Command;
use memory_engine::MemoryEngine;
use memory_engine::types::lifecycle::{Actor, Content, Delivery, NeutralRecord, ToolOutcome};
use memory_engine::types::{Duration, Lane, Timestamp};
use memory_engine::{RecordedEmbedding, read_recorded_embedding};
use predicates::prelude::*;
use serde_json::{Value, json};
use tempfile::TempDir;

const DIM: usize = 4;

fn t0() -> Timestamp {
    Timestamp::from_ymd_hms(2026, 12, 1, 9, 0, 0).unwrap()
}

fn cli(db: &Path) -> Command {
    let mut cmd = Command::cargo_bin("memory-engine-cli").unwrap();
    cmd.env_remove("ME_REDACT_DENYLIST_FILE");
    cmd.arg("--db").arg(db);
    cmd
}

fn delivery(machine: &str, id: &str, secs: i64, lane: &str) -> Delivery {
    Delivery {
        machine: machine.into(),
        event_id: id.into(),
        time: t0() + Duration::seconds(secs),
        seq: 1,
        harness: "claude-code".into(),
        client_version: "1".into(),
        body_sha256: [7; 32],
        body_size: 10,
        received_at: t0(),
        home: "user:u/project:p".into(),
        provenance: json!({ "facts": { "lane": lane }, "dropped": {}, "key": null, "rules": 1 }),
    }
}

async fn capture(e: &MemoryEngine, machine: &str, id: &str, secs: i64, content: Content) {
    let record = NeutralRecord {
        session_id: "s".into(),
        actor: Actor::Main,
        cwd: None,
        harness_version: None,
        content,
    };
    e.record_lifecycle_event(&delivery(machine, id, secs, "alpha"), Ok(record), &[])
        .await
        .unwrap();
}

fn prompt() -> Content {
    Content::Prompt {
        text: Some("hello".into()),
    }
}

fn tool() -> Content {
    Content::ToolUse {
        tool: "Read".into(),
        input: json!({}),
        result: None,
        outcome: ToolOutcome::Success,
        paths: vec![],
        call: None,
        dedup_window_secs: None,
    }
}

/// A store of captures from two machines and a lane correction for each, and no fact.
async fn events_only() -> (TempDir, PathBuf) {
    let dir = TempDir::new().unwrap();
    let db = dir.path().join("memory.db");
    let e = MemoryEngine::builder(DIM).path(&db).build().unwrap();
    capture(&e, "laptop", "p1", 0, prompt()).await;
    capture(&e, "laptop", "t1", 5, tool()).await;
    capture(&e, "desktop", "p1", 0, prompt()).await;
    capture(&e, "desktop", "t1", 5, tool()).await;
    // Not closed: closing would write the snapshot sidecar of a vector index.
    drop(e);
    for (machine, lane) in [("laptop", "beta"), ("desktop", "dbeta")] {
        cli(&db)
            .args([
                "relane",
                "--machine",
                machine,
                "--event-id",
                "p1",
                "--lane",
                lane,
            ])
            .args(["--reason", "wrong lane", "--actor", "operator"])
            .assert()
            .success();
    }
    assert_eq!(
        read_recorded_embedding(&db).unwrap(),
        RecordedEmbedding::Nothing,
        "the fixture records no dimension"
    );
    (dir, db)
}

fn rows(db: &Path, machine: &str) -> Vec<String> {
    let conn = rusqlite::Connection::open(db).unwrap();
    let mut stmt = conn
        .prepare("SELECT * FROM events WHERE json_extract(payload, '$.machine') = ?1 ORDER BY id")
        .unwrap();
    let columns = stmt.column_count();
    stmt.query_map([machine], |r| {
        Ok((0..columns)
            .map(|i| format!("{:?}", r.get_ref(i).unwrap()))
            .collect::<Vec<_>>()
            .join("|"))
    })
    .unwrap()
    .map(Result::unwrap)
    .collect()
}

fn json_out(db: &Path, args: &[&str]) -> Value {
    let out = cli(db)
        .arg("--format")
        .arg("json")
        .args(args)
        .assert()
        .success()
        .get_output()
        .stdout
        .clone();
    serde_json::from_slice(&out).unwrap()
}

#[tokio::test]
async fn stats_and_dump_read_a_store_with_no_fact() {
    let (_dir, db) = events_only().await;

    let stats = json_out(&db, &["stats"]);
    assert_eq!(stats["facts"]["total"], 0);
    assert_eq!(stats["events"]["total"], 6, "four captures, two records");

    assert_eq!(
        json_out(&db, &["dump", "events"]).as_array().unwrap().len(),
        6
    );
    assert_eq!(
        json_out(&db, &["dump", "facts"]).as_array().unwrap().len(),
        0
    );
    let all = json_out(&db, &["dump", "all"]);
    assert_eq!(all["facts"].as_array().unwrap().len(), 0);
    assert_eq!(all["events"].as_array().unwrap().len(), 6);
    assert_eq!(
        read_recorded_embedding(&db).unwrap(),
        RecordedEmbedding::Nothing
    );
}

#[tokio::test]
async fn erase_removes_a_machines_events_and_corrections_and_nothing_else() {
    let (_dir, db) = events_only().await;
    let (laptop, desktop) = (rows(&db, "laptop"), rows(&db, "desktop"));
    assert_eq!(laptop.len(), 3, "two captures and a relane record");
    let sidecar = PathBuf::from(format!("{}.snapshot", db.display()));
    assert!(!sidecar.exists(), "the fixture wrote no sidecar");

    cli(&db)
        .args(["erase", "--machine", "laptop"])
        .assert()
        .success();

    assert!(
        rows(&db, "laptop").is_empty(),
        "its events and its record are gone"
    );
    assert_eq!(
        rows(&db, "desktop"),
        desktop,
        "the other machine is untouched"
    );
    assert_eq!(
        read_recorded_embedding(&db).unwrap(),
        RecordedEmbedding::Nothing,
        "the runtime dimension is never recorded"
    );
    assert!(
        !sidecar.exists(),
        "no sidecar for a vector index that does not exist"
    );

    // The same delivery key, captured again, has the lane it arrives with.
    let e = MemoryEngine::builder(DIM).path(&db).build().unwrap();
    capture(&e, "laptop", "p1", 0, prompt()).await;
    let again = rows(&db, "laptop");
    assert_eq!(again.len(), 1);
    let id: i64 = rusqlite::Connection::open(&db)
        .unwrap()
        .query_row(
            "SELECT id FROM events WHERE json_extract(payload, '$.machine') = 'laptop'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(
        e.effective_lane(id).await.unwrap(),
        Some(Lane::Slug("alpha".into()))
    );
    // Not closed: closing would write the snapshot sidecar of a vector index.
    drop(e);
}

#[tokio::test]
async fn erase_dry_run_and_a_missing_fact_work_on_a_store_with_no_fact() {
    let (_dir, db) = events_only().await;
    let before = (rows(&db, "laptop"), rows(&db, "desktop"));

    cli(&db)
        .args(["erase", "--dry-run", "--machine", "laptop"])
        .assert()
        .success()
        .stdout(predicate::str::contains("would erase"));
    assert_eq!((rows(&db, "laptop"), rows(&db, "desktop")), before);

    cli(&db)
        .args(["erase", "--fact", "1"])
        .assert()
        .failure()
        .stderr(predicate::str::contains("fact 1 not found"))
        .stderr(predicate::str::contains("embedding").not());
    assert_eq!((rows(&db, "laptop"), rows(&db, "desktop")), before);
}

#[tokio::test]
async fn the_commands_that_need_a_dimension_say_why_they_refuse() {
    let (_dir, db) = events_only().await;
    for args in [
        vec!["query", "hello"],
        vec!["inspect", "1"],
        vec!["explain", "1"],
        vec!["outcome-counts", "--fact-id", "1"],
        vec!["export", "-o", "/dev/null"],
    ] {
        cli(&db)
            .args(&args)
            .assert()
            .failure()
            .stderr(predicate::str::contains("holds no fact"))
            .stderr(predicate::str::contains("stats, dump, erase and relane"));
    }
}

#[tokio::test]
async fn a_store_at_an_older_schema_with_no_dimension_is_refused_with_the_migration_instruction() {
    let (_dir, db) = events_only().await;
    rusqlite::Connection::open(&db)
        .unwrap()
        .execute(
            "UPDATE config SET value = '1' WHERE key = 'schema_version'",
            [],
        )
        .unwrap();
    let before = rows(&db, "laptop");
    for args in [
        vec!["erase", "--machine", "laptop"],
        vec!["erase", "--dry-run", "--machine", "laptop"],
    ] {
        cli(&db)
            .args(&args)
            .assert()
            .failure()
            .stderr(predicate::str::contains("run migrate first"));
    }
    assert_eq!(rows(&db, "laptop"), before);
}
