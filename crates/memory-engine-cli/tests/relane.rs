//! `relane`: the maintenance command that corrects the lane of captured events by appending a
//! record (#1215, ADR-0021 section 12). A real store and the real binary exercise the offline
//! boundary: the store lock, the batch refusal, the record, and the effective lanes a reader
//! folds from it.

use std::path::{Path, PathBuf};

use assert_cmd::Command;
use memory_engine::inspect::ReplayFilter;
use memory_engine::types::lifecycle::{Actor, Content, Delivery, NeutralRecord, ToolOutcome};
use memory_engine::types::{Duration, EventType, Lane, NewEvent, Timestamp};
use memory_engine::{MemoryEngine, StoreLock};
use predicates::prelude::*;
use serde_json::{Value, json};
use tempfile::TempDir;

const DIM: usize = 4;
const CALL1: &str = "aaaaaaaaaaaaaaaa";
const CALL2: &str = "bbbbbbbbbbbbbbbb";
const CALL3: &str = "cccccccccccccccc";

fn t0() -> Timestamp {
    Timestamp::from_ymd_hms(2026, 12, 1, 9, 0, 0).unwrap()
}

fn token() -> String {
    format!("me_{}", "Zq7Xw3Rt9Lp2Vb6Nm4Kc8Hd1Fs5Gj0Ay")
}

fn cli(db: &Path) -> Command {
    let mut cmd = Command::cargo_bin("memory-engine-cli").unwrap();
    cmd.env_remove("ME_REDACT_DENYLIST_FILE");
    cmd.arg("--db").arg(db);
    cmd
}

/// `relane` for `machine`, on `ids`, with the arguments after them.
fn relane(db: &Path, machine: &str, ids: &[&str], rest: &[&str]) -> assert_cmd::assert::Assert {
    let mut cmd = cli(db);
    cmd.args(["--format", "json", "relane", "--machine", machine]);
    for id in ids {
        cmd.args(["--event-id", id]);
    }
    cmd.args(rest).assert()
}

fn applied(db: &Path, machine: &str, ids: &[&str], rest: &[&str]) -> Value {
    let out = relane(db, machine, ids, rest)
        .success()
        .get_output()
        .stdout
        .clone();
    serde_json::from_slice(&out).unwrap()
}

const WHY: [&str; 4] = ["--reason", "wrong lane", "--actor", "operator"];

fn args<'a>(lane: &'a [&'a str]) -> Vec<&'a str> {
    lane.iter().chain(WHY.iter()).copied().collect()
}

fn sql(db: &Path, sql: &str) -> Vec<String> {
    let conn = rusqlite::Connection::open(db).unwrap();
    let mut stmt = conn.prepare(sql).unwrap();
    let columns = stmt.column_count();
    stmt.query_map([], |r| {
        Ok((0..columns)
            .map(|i| format!("{:?}", r.get_ref(i).unwrap()))
            .collect::<Vec<_>>()
            .join("|"))
    })
    .unwrap()
    .map(Result::unwrap)
    .collect()
}

fn sql_i64(db: &Path, sql: &str) -> i64 {
    rusqlite::Connection::open(db)
        .unwrap()
        .query_row(sql, [], |r| r.get(0))
        .unwrap()
}

fn record_payload(db: &Path, id: i64) -> Value {
    let text: String = rusqlite::Connection::open(db)
        .unwrap()
        .query_row("SELECT payload FROM events WHERE id = ?1", [id], |r| {
            r.get(0)
        })
        .unwrap();
    serde_json::from_str(&text).unwrap()
}

fn events(db: &Path) -> Vec<String> {
    sql(db, "SELECT * FROM events ORDER BY id")
}

fn delivery(machine: &str, id: &str, secs: i64, lane: Option<&str>) -> Delivery {
    let facts = lane.map_or_else(|| json!({}), |l| json!({ "lane": l }));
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
        provenance: json!({ "facts": facts, "dropped": {}, "key": null, "rules": 1 }),
    }
}

fn neutral(content: Content) -> NeutralRecord {
    NeutralRecord {
        session_id: "s".into(),
        actor: Actor::Main,
        cwd: None,
        harness_version: None,
        content,
    }
}

async fn prompt(e: &MemoryEngine, machine: &str, id: &str, lane: Option<&str>) {
    let content = Content::Prompt {
        text: Some("hello".into()),
    };
    e.record_lifecycle_event(&delivery(machine, id, 0, lane), Ok(neutral(content)), &[])
        .await
        .unwrap();
}

async fn tool(e: &MemoryEngine, machine: &str, id: &str, secs: i64, lane: &str, call: &str) {
    let content = Content::ToolUse {
        tool: "Read".into(),
        input: json!({}),
        result: None,
        outcome: ToolOutcome::Success,
        paths: vec![],
        call: Some(call.into()),
        dedup_window_secs: None,
    };
    e.record_lifecycle_event(
        &delivery(machine, id, secs, Some(lane)),
        Ok(neutral(content)),
        &[],
    )
    .await
    .unwrap();
}

fn new_event(
    event_type: EventType,
    source: &str,
    origin: &str,
    payload: Value,
    time: Timestamp,
) -> NewEvent {
    NewEvent {
        timestamp: time,
        event_type,
        payload,
        source: source.into(),
        session_id: None,
        scope_id: 1,
        origin_node_id: origin.into(),
        sequence_id: 0,
        created_at: None,
    }
}

async fn call_record(e: &MemoryEngine, machine: &str, call: &str, lane: Option<&str>) {
    let facts = lane.map_or_else(|| json!({}), |l| json!({ "lane": l }));
    let payload = json!({
        "call": call, "tool": "remember", "machine": machine,
        "project": { "facts": facts, "dropped": {}, "key": null, "rules": 1 },
    });
    e.ingest(&new_event(EventType::MemoryOp, "mcp", "mcp", payload, t0()))
        .await
        .unwrap();
}

/// What a fixture's rows are called, by `(machine, delivery ID or call line)`.
struct Store {
    _dir: TempDir,
    db: PathBuf,
}

impl Store {
    /// laptop: prompts `p1` (alpha), `p2` (no lane), `p3` ("~ stage 2"), a backfilled copy `bf`
    /// (alpha); MCP call records `CALL1` (no lane of its own), `CALL2` (lane "own") and tool
    /// captures `late` (30 s) and `first` (10 s) of `CALL1`, `owned` of `CALL2`, and one that
    /// names no call. desktop: prompt `p1` (alpha), a call record `CALL3` and its tool `d`, and
    /// a tool that names laptop's `CALL1`, which links nothing.
    async fn new() -> Self {
        let dir = TempDir::new().unwrap();
        let db = dir.path().join("memory.db");
        let mut e = MemoryEngine::builder(DIM).path(&db).build().unwrap();
        prompt(&e, "laptop", "p1", Some("alpha")).await;
        prompt(&e, "laptop", "p2", None).await;
        prompt(&e, "laptop", "p3", Some("~ stage 2")).await;
        prompt(&e, "desktop", "p1", Some("alpha")).await;
        let facts = json!({ "lane": "alpha" });
        let backfilled = json!({
            "machine": "laptop", "event_id": "bf",
            "project": { "facts": facts, "dropped": {}, "key": null, "rules": 1 },
        });
        e.ingest(&new_event(
            EventType::Interaction,
            "backfill",
            "backfill",
            backfilled,
            t0(),
        ))
        .await
        .unwrap();
        call_record(&e, "laptop", CALL1, None).await;
        call_record(&e, "laptop", CALL2, Some("own")).await;
        call_record(&e, "desktop", CALL3, None).await;
        tool(&e, "laptop", "late", 30, "late", CALL1).await;
        tool(&e, "laptop", "first", 10, "first", CALL1).await;
        tool(&e, "laptop", "owned", 5, "tool", CALL2).await;
        tool(&e, "laptop", "nolink", 6, "x", "dddddddddddddddd").await;
        tool(&e, "desktop", "d", 1, "dlane", CALL3).await;
        tool(&e, "desktop", "cross", 2, "other", CALL1).await;
        e.close().await.unwrap();
        Self { _dir: dir, db }
    }

    /// Give the captures `ids` the shape captures had before they stored their link: only
    /// their receipt names the call.
    fn make_legacy(&self, ids: &[&str]) {
        let conn = rusqlite::Connection::open(&self.db).unwrap();
        for id in ids {
            let changed = conn
                .execute(
                    "UPDATE events SET payload = json_remove(payload, '$.linked_call_event')
                      WHERE json_extract(payload, '$.event_id') = ?1",
                    [id],
                )
                .unwrap();
            assert!(changed >= 1);
        }
    }

    fn row(&self, machine: &str, key: &str) -> i64 {
        row_in(&self.db, machine, key)
    }
}

/// The row of the capture `(machine, event ID)` or of the call record `key` of `machine`.
fn row_in(db: &Path, machine: &str, key: &str) -> i64 {
    sql_i64(
        db,
        &format!(
            "SELECT MIN(id) FROM events
              WHERE json_extract(payload, '$.machine') = '{machine}'
                AND (json_extract(payload, '$.event_id') = '{key}'
                  OR json_extract(payload, '$.call') = '{key}')"
        ),
    )
}

/// Record an embedding dimension in the store, as a first embedded fact does.
async fn give_a_dimension(e: &MemoryEngine) {
    e.add_fact_precomputed(
        &memory_engine::AddFactRequest {
            content: "The sky is blue".into(),
            fact_type: memory_engine::FactType::Episodic,
            source_event_id: None,
            scope: Some("unscoped:desktop".into()),
            opts: None,
        },
        vec![0.1, 0.2, 0.3, 0.4],
        &memory_engine::EmbeddingFingerprint::new("mock", "test", 4),
        None,
    )
    .await
    .unwrap();
}

async fn lane(db: &Path, row: i64) -> Option<String> {
    let engine = MemoryEngine::builder(DIM)
        .path(db)
        .read_only(true)
        .build()
        .unwrap();
    engine
        .effective_lane(row)
        .await
        .unwrap()
        .map(|l| l.as_str().to_owned())
}

#[allow(clippy::unnecessary_wraps)] // the answer of `lane` to compare with
fn slug(text: &str) -> Option<String> {
    Some(text.to_owned())
}

#[tokio::test]
async fn a_correction_appends_one_record_and_changes_no_captured_event() {
    let store = Store::new().await;
    let db = &store.db;
    let before = events(db);
    let (p1, p2, p3, bf, d1) = (
        store.row("laptop", "p1"),
        store.row("laptop", "p2"),
        store.row("laptop", "p3"),
        store.row("laptop", "bf"),
        store.row("desktop", "p1"),
    );

    // A batch with a repeated ID, a live capture and a backfilled one, on one machine.
    let done = applied(
        db,
        "laptop",
        &["p1", "p2", "p1", "bf"],
        &args(&["--lane", "beta"]),
    );
    assert_eq!(done["appended"], true);
    assert_eq!(done["events"], 3);
    let after = events(db);
    assert_eq!(after.len(), before.len() + 1);
    assert_eq!(
        after[..before.len()],
        before,
        "every captured field is kept"
    );
    assert_eq!(done["record"], i64::try_from(after.len()).unwrap());
    let record = record_payload(db, done["record"].as_i64().unwrap());
    assert_eq!(
        record,
        json!({
            "op": "relane", "version": 1, "machine": "laptop",
            "event_rows": [p1, p2, bf], "lane": "beta", "reason": "wrong lane",
            "actor": "operator", "legacy_call_links": [],
        })
    );

    for row in [p1, p2, bf] {
        assert_eq!(lane(db, row).await, slug("beta"));
    }
    assert_eq!(lane(db, p3).await, slug("~ stage 2"), "an unnamed capture");
    assert_eq!(
        lane(db, d1).await,
        slug("alpha"),
        "another machine's, same ID"
    );

    // The same effective lane again: nothing is appended, whatever reason and actor say.
    let same = applied(
        db,
        "laptop",
        &["p1"],
        &[
            "--lane",
            "beta",
            "--reason",
            "other words",
            "--actor",
            "someone",
        ],
    );
    assert_eq!(
        (same["appended"].clone(), same["record"].clone()),
        (json!(false), Value::Null)
    );
    assert_eq!(events(db).len(), after.len());

    // Clear it, clear it again, then put one back.
    assert_eq!(
        applied(db, "laptop", &["p1"], &args(&["--no-lane"]))["appended"],
        true
    );
    assert_eq!(lane(db, p1).await, None);
    assert_eq!(
        applied(db, "laptop", &["p1"], &args(&["--no-lane"]))["appended"],
        false
    );
    assert_eq!(
        applied(db, "laptop", &["p1"], &args(&["--lane", "alpha"]))["appended"],
        true
    );
    assert_eq!(lane(db, p1).await, slug("alpha"));
    assert_eq!(events(db).len(), after.len() + 2);

    cli(db)
        .args([
            "relane",
            "--machine",
            "desktop",
            "--event-id",
            "p1",
            "--lane",
            "x",
        ])
        .args(WHY)
        .assert()
        .success()
        .stdout(predicate::str::contains("relaned 1 event(s): record"));
    assert_eq!(lane(db, d1).await, slug("x"));
    assert_eq!(lane(db, p1).await, slug("alpha"), "a machine's own IDs");
}

#[tokio::test]
async fn a_long_slug_and_a_provisional_label_are_kept_as_given() {
    let store = Store::new().await;
    let db = &store.db;
    let p2 = store.row("laptop", "p2");
    let long = "a".repeat(Lane::MAX_BYTES);
    applied(db, "laptop", &["p2"], &args(&["--lane", &long]));
    assert_eq!(lane(db, p2).await, slug(&long));
    applied(db, "laptop", &["p2"], &args(&["--lane", "~ stage 3"]));
    assert_eq!(lane(db, p2).await, slug("~ stage 3"));
    relane(
        db,
        "laptop",
        &["p2"],
        &args(&["--lane", &format!("{long}a")]),
    )
    .failure();
}

#[tokio::test]
async fn a_refused_command_writes_nothing_and_echoes_none_of_its_values() {
    let store = Store::new().await;
    let db = &store.db;
    let before = events(db);
    let secret = format!(
        "api_key={}{}",
        "a3f1b2c4d5e6f7a8".repeat(2),
        "qWeRtYuIoPaSdFgHjKl9876"
    );
    let token = token();
    let missing = "zzz-unknown-event";

    // A live server holds the lock.
    let lock = StoreLock::acquire(db).unwrap();
    relane(db, "laptop", &["p1"], &args(&["--lane", "beta"]))
        .failure()
        .code(1)
        .stderr(predicate::str::contains(
            "stop the memory-engine server first",
        ));
    drop(lock);

    let tail = |lane: &'static [&'static str]| args(lane);
    let cases: Vec<(&str, Vec<&str>, Vec<&str>)> = vec![
        (
            "laptop",
            vec!["p1", "p2", missing],
            tail(&["--lane", "beta"]),
        ),
        ("laptop", vec!["p1"], tail(&["--lane", "bad\u{7}lane"])),
        ("laptop", vec!["p1"], tail(&["--lane", ""])),
        (
            "laptop",
            vec!["p1"],
            vec!["--lane", &token, "--reason", "r", "--actor", "o"],
        ),
        ("laptop", vec![&token], tail(&["--lane", "beta"])),
        (&token, vec!["p1"], tail(&["--lane", "beta"])),
        ("Laptop", vec!["p1"], tail(&["--lane", "beta"])),
        (
            "laptop",
            vec!["p1"],
            vec!["--lane", "beta", "--reason", "  ", "--actor", "o"],
        ),
        (
            "laptop",
            vec!["p1"],
            vec!["--lane", "beta", "--reason", "r", "--actor", &secret],
        ),
        ("nowhere", vec!["p1"], tail(&["--lane", "beta"])),
    ];
    for (machine, ids, rest) in cases {
        let out = relane(db, machine, &ids, &rest)
            .failure()
            .get_output()
            .clone();
        let said = String::from_utf8_lossy(&out.stderr).into_owned()
            + &String::from_utf8_lossy(&out.stdout);
        for raw in [token.as_str(), secret.as_str(), missing, "bad\u{7}lane"] {
            assert!(!said.contains(raw), "{said}");
        }
    }
    // Both of `--lane` and `--no-lane`, and neither, are refused by the parser.
    relane(db, "laptop", &["p1"], &args(&["--lane", "a", "--no-lane"])).failure();
    relane(db, "laptop", &["p1"], &WHY).failure();
    assert_eq!(events(db), before);
}

#[tokio::test]
async fn a_tool_event_stores_its_link_and_the_call_follows_the_first_one() {
    let store = Store::new().await;
    let db = &store.db;
    let (call1, call2, call3) = (
        store.row("laptop", CALL1),
        store.row("laptop", CALL2),
        store.row("desktop", CALL3),
    );
    let (first, owned) = (store.row("laptop", "first"), store.row("laptop", "owned"));
    assert_eq!(
        sql_i64(
            db,
            "SELECT COUNT(*) FROM events
              WHERE json_extract(payload, '$.linked_call_event') IS NOT NULL"
        ),
        4,
        "the linked captures: late, first, owned, d; the cross-machine and unknown ones link nothing"
    );

    assert_eq!(
        lane(db, call1).await,
        slug("first"),
        "first by order key, not by row"
    );
    assert_eq!(
        lane(db, call2).await,
        slug("own"),
        "the request's own lane wins"
    );
    assert_eq!(lane(db, call3).await, slug("dlane"));

    applied(db, "laptop", &["first"], &args(&["--lane", "fixed"]));
    assert_eq!(lane(db, call1).await, slug("fixed"));
    // A cleared lane is the answer: the call does not fall through to the next tool.
    applied(db, "laptop", &["first"], &args(&["--no-lane"]));
    assert_eq!(lane(db, call1).await, None);
    applied(db, "laptop", &["owned"], &args(&["--lane", "elsewhere"]));
    assert_eq!(lane(db, call2).await, slug("own"));
    assert_eq!(lane(db, owned).await, slug("elsewhere"));
    assert_eq!(lane(db, first).await, None);
}

#[tokio::test]
async fn a_legacy_receipt_link_is_copied_into_the_record_and_found_again_from_the_log_alone() {
    let store = Store::new().await;
    let db = &store.db;
    // Both tools of CALL1 predate the stored link.
    store.make_legacy(&["late", "first"]);
    let call1 = store.row("laptop", CALL1);
    let (late, first) = (store.row("laptop", "late"), store.row("laptop", "first"));
    assert_eq!(
        lane(db, call1).await,
        slug("first"),
        "read from the receipts"
    );

    // The later tool is corrected: the earlier one, outside the batch, is still first.
    let done = applied(db, "laptop", &["late"], &args(&["--lane", "zzz"]));
    assert_eq!(lane(db, call1).await, slug("first"));
    let record = record_payload(db, done["record"].as_i64().unwrap());
    assert_eq!(
        record["legacy_call_links"],
        json!([[call1, first]]),
        "the earliest legacy link of the call, not the corrected tool's"
    );

    let rows = [
        call1,
        late,
        first,
        store.row("laptop", "p1"),
        store.row("desktop", "p1"),
    ];
    // The event rows alone, at the same row IDs, have no receipt: the record is the evidence.
    let replay = TempDir::new().unwrap();
    let copy = replay_events(db, &replay.path().join("one.db"));
    for row in rows {
        assert_eq!(lane(&copy, row).await, lane(db, row).await, "row {row}");
    }

    applied(db, "laptop", &["first"], &args(&["--no-lane"]));
    assert_eq!(lane(db, call1).await, None);
    let copy = replay_events(db, &replay.path().join("two.db"));
    for row in rows {
        assert_eq!(lane(&copy, row).await, lane(db, row).await, "row {row}");
    }
    assert_eq!(lane(&copy, late).await, slug("zzz"));
}

/// A new store holding only the rows of `db`'s event log, at the same row IDs.
fn replay_events(db: &Path, copy: &Path) -> PathBuf {
    drop(MemoryEngine::builder(DIM).path(copy).build().unwrap());
    let conn = rusqlite::Connection::open(copy).unwrap();
    conn.execute("ATTACH DATABASE ?1 AS live", [db.to_str().unwrap()])
        .unwrap();
    conn.execute(
        "INSERT INTO events (id, timestamp, event_type, payload, source, session_id, scope_id,
                             origin_node_id, sequence_id, created_at, event_revision)
         SELECT id, timestamp, event_type, payload, source, session_id, 1,
                origin_node_id, sequence_id, created_at, event_revision
           FROM live.events ORDER BY id",
        [],
    )
    .unwrap();
    let receipts: i64 = conn
        .query_row("SELECT COUNT(*) FROM lifecycle_receipts", [], |r| r.get(0))
        .unwrap();
    assert_eq!(receipts, 0);
    conn.execute("DETACH DATABASE live", []).unwrap();
    copy.to_path_buf()
}

#[tokio::test]
async fn a_snapshot_restore_keeps_the_correction_at_the_same_rows() {
    let store = Store::new().await;
    let db = &store.db;
    let p1 = store.row("laptop", "p1");
    applied(db, "laptop", &["p1"], &args(&["--lane", "beta"]));

    let dir = TempDir::new().unwrap();
    let backup = dir.path().join("backup.db");
    rusqlite::Connection::open(db)
        .unwrap()
        .execute("VACUUM INTO ?1", [backup.to_str().unwrap()])
        .unwrap();
    let restored = dir.path().join("restored.db");
    let engine = MemoryEngine::restore_sqlite(
        &backup,
        &memory_engine::EngineConfig::new(restored.clone(), DIM),
    )
    .unwrap();
    assert_eq!(
        engine.effective_lane(p1).await.unwrap(),
        Some(Lane::Slug("beta".into()))
    );
    // Row IDs are what the record binds to: a recapture after the restore gets a new one.
    assert_eq!(row_in(&restored, "laptop", "p1"), p1);
}

#[tokio::test]
async fn an_event_only_store_keeps_no_recorded_dimension() {
    let store = Store::new().await;
    let db = &store.db;
    let nothing = memory_engine::read_recorded_embedding(db).unwrap();
    assert_eq!(nothing, memory_engine::RecordedEmbedding::Nothing);
    applied(db, "laptop", &["p1"], &args(&["--lane", "beta"]));
    assert_eq!(memory_engine::read_recorded_embedding(db).unwrap(), nothing);
    assert_eq!(lane(db, store.row("laptop", "p1")).await, slug("beta"));

    // A store that records a dimension keeps it.
    let embedded = TempDir::new().unwrap();
    let edb = embedded.path().join("memory.db");
    let mut e = MemoryEngine::builder(DIM).path(&edb).build().unwrap();
    prompt(&e, "laptop", "p1", Some("alpha")).await;
    give_a_dimension(&e).await;
    e.close().await.unwrap();
    let recorded = memory_engine::read_recorded_embedding(&edb).unwrap();
    assert_eq!(recorded.dim(), Some(DIM));
    applied(&edb, "laptop", &["p1"], &args(&["--lane", "beta"]));
    assert_eq!(
        memory_engine::read_recorded_embedding(&edb).unwrap(),
        recorded
    );
}

#[tokio::test]
async fn erasing_a_machine_erases_its_corrections_and_a_recapture_starts_clean() {
    let store = Store::new().await;
    let db = &store.db;
    applied(db, "laptop", &["p1"], &args(&["--lane", "beta"]));
    applied(db, "desktop", &["p1"], &args(&["--lane", "dbeta"]));
    let desktop_p1 = store.row("desktop", "p1");
    let relanes = |machine: &str| {
        sql_i64(
            db,
            &format!(
                "SELECT COUNT(*) FROM events
                  WHERE json_extract(payload, '$.op') = 'relane'
                    AND json_extract(payload, '$.machine') = '{machine}'"
            ),
        )
    };
    assert_eq!(relanes("laptop"), 1);

    let mut engine = MemoryEngine::builder(DIM).path(db).build().unwrap();
    give_a_dimension(&engine).await;
    engine.close().await.unwrap();
    cli(db)
        .args(["erase", "--machine", "laptop"])
        .assert()
        .success();
    assert_eq!(relanes("laptop"), 0, "its record went with its events");
    assert_eq!(relanes("desktop"), 1);

    // The same delivery key, captured again, has the lane it arrives with.
    let engine = MemoryEngine::builder(DIM).path(db).build().unwrap();
    prompt(&engine, "laptop", "p1", Some("alpha")).await;
    let again = engine
        .replay_events(&ReplayFilter::default())
        .await
        .unwrap()
        .into_iter()
        .find(|e| e.payload["event_id"] == "p1" && e.payload["machine"] == "laptop")
        .unwrap()
        .id;
    assert_eq!(
        engine.effective_lane(again).await.unwrap(),
        Some(Lane::Slug("alpha".into()))
    );
    assert_eq!(
        engine.effective_lane(desktop_p1).await.unwrap(),
        Some(Lane::Slug("dbeta".into())),
        "the other machine's correction survives"
    );
}

#[tokio::test]
async fn a_store_from_an_older_schema_is_refused_with_the_migration_instruction() {
    let store = Store::new().await;
    let db = &store.db;
    rusqlite::Connection::open(db)
        .unwrap()
        .execute(
            "UPDATE config SET value = '1' WHERE key = 'schema_version'",
            [],
        )
        .unwrap();
    let before = events(db);
    relane(db, "laptop", &["p1"], &args(&["--lane", "beta"]))
        .failure()
        .stderr(predicate::str::contains("run migrate first"));
    assert_eq!(events(db), before);
}
