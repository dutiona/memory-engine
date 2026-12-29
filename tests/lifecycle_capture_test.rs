//! The neutral lifecycle core (#1025, ADR-0020 §2, §5, §6): `MemoryEngine::record_lifecycle_event`
//! applies one neutral record under the capture contract. The adapter, the route and the segment
//! rows have their own tests; this is what the engine decides.
#![allow(clippy::unwrap_used)] // test code: panic-on-unwrap is the intended failure signal (#725)

use std::path::PathBuf;

use memory_engine::MemoryEngine;
use memory_engine::inspect::ReplayFilter;
use memory_engine::read_quarantined;
use memory_engine::read_redaction_counts;
use memory_engine::types::lifecycle::{
    Actor, BodyFault, Content, Delivery, NeutralRecord, ParseClass, ParseFailure, Recorded,
    StopOutcome, ToolOutcome,
};
use memory_engine::types::{Duration, Timestamp};
use memory_engine::types::{Event, EventType, Fact};
use rusqlite::Connection;
use serde_json::{Value, json};

const DIM: usize = 4;
const BODY_LIMIT: usize = 16 * 1024 * 1024;

fn t0() -> Timestamp {
    Timestamp::from_ymd_hms(2026, 11, 21, 9, 0, 0).unwrap()
}

struct Store {
    dir: tempfile::TempDir,
    db: PathBuf,
    engine: MemoryEngine,
}

impl Store {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("memory.db");
        let engine = MemoryEngine::builder(DIM).path(&db).build().unwrap();
        Self { dir, db, engine }
    }

    async fn close(mut self) -> (tempfile::TempDir, PathBuf) {
        self.engine.close().await.unwrap();
        (self.dir, self.db)
    }

    async fn events(&self) -> Vec<Event> {
        self.engine
            .replay_events(&ReplayFilter::default())
            .await
            .unwrap()
    }

    async fn captured(&self) -> Vec<Event> {
        let mut events = self.events().await;
        events.retain(|e| e.source == "lifecycle");
        events
    }

    async fn facts(&self) -> Vec<Fact> {
        self.engine.list_active_facts(None).await.unwrap()
    }

    /// Deliver `content` as `event_id`, `secs` after `t0` on the client's clock, received at `t0`.
    async fn send(&self, event_id: &str, secs: i64, content: Content) -> Recorded {
        self.send_as(event_id, secs, Actor::Main, content).await
    }

    async fn send_as(&self, event_id: &str, secs: i64, actor: Actor, content: Content) -> Recorded {
        let delivery = delivery(event_id, secs);
        let record = record("s", actor, content);
        self.engine
            .record_lifecycle_event(&delivery, Ok(record), &[])
            .await
            .unwrap()
    }
}

fn delivery(event_id: &str, secs: i64) -> Delivery {
    Delivery {
        machine: "laptop".into(),
        event_id: event_id.into(),
        time: t0() + Duration::seconds(secs),
        seq: 1,
        harness: "claude-code".into(),
        client_version: "1.0.0".into(),
        body_sha256: *blake3::hash(event_id.as_bytes()).as_bytes(),
        body_size: 100,
        received_at: t0(),
        home: "user:u/project:p".into(),
        provenance: json!({ "facts": {}, "dropped": {}, "key": null, "rules": 1 }),
    }
}

fn record(session: &str, actor: Actor, content: Content) -> NeutralRecord {
    NeutralRecord {
        session_id: session.into(),
        actor,
        cwd: None,
        harness_version: None,
        content,
    }
}

fn prompt(text: &str) -> Content {
    Content::Prompt {
        text: Some(text.into()),
    }
}

fn stop(outcome: StopOutcome, message: &str) -> Content {
    Content::Stop {
        outcome,
        message: Some(message.into()),
    }
}

fn compact(summary: &str) -> Content {
    Content::Compact {
        trigger: Some("manual".into()),
        summary: summary.into(),
    }
}

fn tool(paths: &[&str], cwd: Option<&str>) -> (Content, Option<String>) {
    (
        Content::ToolUse {
            tool: "Read".into(),
            input: json!({ "file_path": paths.first().copied().unwrap_or("/x") }),
            result: Some("contents".into()),
            outcome: ToolOutcome::Success,
            paths: paths.iter().map(|p| (*p).to_owned()).collect(),
            call: None,
            dedup_window_secs: Some(300),
        },
        cwd.map(str::to_owned),
    )
}

fn subagent() -> Actor {
    Actor::Subagent {
        id: Some("agent-1".into()),
        kind: Some("Explore".into()),
    }
}

fn token() -> String {
    format!("me_{}", "Zq7Xw3Rt9Lp2Vb6Nm4Kc8Hd1Fs5Gj0Ay")
}

fn stored_fact(recorded: &Recorded) -> Option<i64> {
    match recorded {
        Recorded::Stored { fact } => *fact,
        other => panic!("expected a stored event, got {other:?}"),
    }
}

fn sql_i64(db: &std::path::Path, sql: &str) -> i64 {
    Connection::open(db)
        .unwrap()
        .query_row(sql, [], |r| r.get(0))
        .unwrap()
}

#[tokio::test]
async fn only_main_completed_stops_and_main_compacts_become_facts() {
    let s = Store::new();
    let completed = stop(StopOutcome::Completed, "final answer");
    let results = [
        ("main-stop", s.send("a", 0, completed.clone()).await, true),
        (
            "empty message",
            s.send("b", 1, stop(StopOutcome::Completed, "")).await,
            false,
        ),
        (
            "no message",
            s.send(
                "c",
                2,
                Content::Stop {
                    outcome: StopOutcome::Completed,
                    message: None,
                },
            )
            .await,
            false,
        ),
        (
            "api error",
            s.send("d", 3, stop(StopOutcome::ApiError, "server_error"))
                .await,
            false,
        ),
        (
            "subagent stop",
            s.send_as("e", 4, subagent(), completed).await,
            false,
        ),
        (
            "main compact",
            s.send("f", 5, compact("the summary")).await,
            true,
        ),
        (
            "subagent compact",
            s.send_as("g", 6, subagent(), compact("not mine")).await,
            false,
        ),
        ("prompt", s.send("h", 7, prompt("hello")).await, false),
    ];
    for (name, recorded, becomes_fact) in &results {
        assert_eq!(stored_fact(recorded).is_some(), *becomes_fact, "{name}");
    }

    let facts = s.facts().await;
    let contents: Vec<&str> = facts.iter().map(|f| f.content.as_str()).collect();
    assert_eq!(contents, ["final answer", "the summary"]);
    let captures: Vec<&str> = facts
        .iter()
        .map(|f| f.metadata["capture"].as_str().unwrap())
        .collect();
    assert_eq!(captures, ["final_message", "compaction_summary"]);
    for fact in &facts {
        assert_eq!(fact.metadata["machine"], "laptop");
        assert_eq!(fact.metadata["session_id"], "s");
        assert!(fact.embedding.is_empty(), "queued without a vector");
    }
    assert_eq!(s.captured().await.len(), 8, "every event is stored");
}

/// Only an import may leave its home out (#1172): a live capture with none is refused, and stores
/// nothing.
#[tokio::test]
async fn a_live_capture_with_no_home_is_refused() {
    let store = Store::new();
    let nowhere = Delivery {
        home: String::new(),
        ..delivery("e1", 0)
    };
    let record = record("s", Actor::Main, prompt("Add a flag."));
    let refused = store
        .engine
        .record_lifecycle_event(&nowhere, Ok(record), &[])
        .await;
    assert!(
        matches!(
            refused,
            Err(memory_engine::MemoryError::Conflict(
                memory_engine::ConflictError::ScopeLabel(_)
            ))
        ),
        "{refused:?}"
    );
    assert_eq!(store.events().await.len(), 0);
}

#[tokio::test]
async fn a_two_mib_prompt_and_final_message_are_kept_whole() {
    let s = Store::new();
    let aws = format!("AKIA{}", "IOSFODNN7EXAMPLE");
    let prose = "word ".repeat(2 * 1024 * 1024 / 5);
    let text = format!("{prose}{aws}");
    let whole = format!("{prose}[REDACTED:aws-access-key]");

    s.send("a", 0, prompt(&text)).await;
    let recorded = s.send("b", 1, stop(StopOutcome::Completed, &text)).await;

    let payloads: Vec<Value> = s.captured().await.into_iter().map(|e| e.payload).collect();
    assert_eq!(payloads[0]["prompt"], whole);
    assert_eq!(payloads[1]["message"], whole);
    let fact = s
        .engine
        .get_fact(stored_fact(&recorded).unwrap())
        .await
        .unwrap();
    assert_eq!(fact.content, whole);
}

#[tokio::test]
async fn the_engine_refuses_a_record_off_its_invariants() {
    let s = Store::new();
    let refuse = |delivery: Delivery, record: NeutralRecord| {
        let engine = &s.engine;
        async move {
            let got = engine
                .record_lifecycle_event(&delivery, Ok(record), &[])
                .await
                .unwrap();
            assert!(matches!(got, Recorded::Refused(_)), "{got:?}");
        }
    };
    let ok = || record("s", Actor::Main, prompt("hi"));

    refuse(delivery("a", 0), record("s", Actor::Main, compact(""))).await;
    refuse(delivery("b", 0), record("", Actor::Main, prompt("hi"))).await;
    refuse(
        delivery("c", 0),
        record(&"x".repeat(257), Actor::Main, prompt("hi")),
    )
    .await;
    let big = Delivery {
        body_size: u64::try_from(BODY_LIMIT).unwrap() + 1,
        ..delivery("d", 0)
    };
    refuse(big, ok()).await;
    refuse(
        delivery("e", 0),
        record("s", Actor::Main, prompt(&"x".repeat(BODY_LIMIT + 1))),
    )
    .await;
    // A tool name over the 1 MiB write limit is refused as an item, never an error (#1135).
    let (mut long_tool, _) = tool(&[], None);
    if let Content::ToolUse { tool: name, .. } = &mut long_tool {
        *name = "x".repeat(1024 * 1024 + 1);
    }
    refuse(delivery("f", 0), record("s", Actor::Main, long_tool)).await;

    assert!(s.events().await.is_empty(), "nothing was written");
    assert!(s.facts().await.is_empty(), "no memory was made");
    // No key was taken: the same events are stored once they are valid.
    for id in ["a", "b", "c", "d", "e", "f"] {
        let again = s
            .engine
            .record_lifecycle_event(&delivery(id, 0), Ok(ok()), &[])
            .await
            .unwrap();
        assert!(matches!(again, Recorded::Stored { .. }), "{id}: {again:?}");
    }
}

/// A prompt that fills a body of exactly 16 MiB, dense with short secrets whose placeholders are
/// longer than they are and with control characters that JSON re-escapes, is stored whole and
/// redacted: its payload is larger than the body it came from.
#[tokio::test]
async fn a_text_at_the_body_limit_is_kept_whole_after_expansion() {
    let s = Store::new();
    let aws = format!("AKIA{}", "IOSFODNN7EXAMPLE");
    let unit = format!("{aws}\u{1} ");
    let text = unit.repeat(BODY_LIMIT / unit.len());
    let body_size = u64::try_from(text.len()).unwrap();
    assert!(text.len() <= BODY_LIMIT && BODY_LIMIT - text.len() < unit.len());
    let delivery = Delivery {
        body_size,
        ..delivery("a", 0)
    };

    let recorded = s
        .engine
        .record_lifecycle_event(&delivery, Ok(record("s", Actor::Main, prompt(&text))), &[])
        .await
        .unwrap();

    assert!(matches!(recorded, Recorded::Stored { .. }), "{recorded:?}");
    let stored = s.captured().await.remove(0).payload;
    let prompt = stored["prompt"].as_str().unwrap();
    let placeholder = "[REDACTED:aws-access-key]";
    assert_eq!(
        prompt.matches(placeholder).count(),
        text.matches(&aws).count()
    );
    assert!(!prompt.contains(&aws));
    assert!(
        serde_json::to_string(&stored).unwrap().len() > usize::try_from(body_size).unwrap(),
        "the stored payload is larger than the body"
    );
}

#[tokio::test]
async fn a_captured_memory_is_never_a_reminder() {
    let store = Store::new();
    // A client's clock behind the server's, equal to it, and ahead of it.
    for (id, secs) in [("late", -60), ("same", 0), ("ahead", 60)] {
        let said = stop(StopOutcome::Completed, &format!("said {id}"));
        store.send(id, secs, said).await;
    }
    assert_eq!(store.facts().await.len(), 3);
    let due = store
        .engine
        .list_due(Timestamp::now(), Some("user:u/project:p"))
        .await
        .unwrap();
    assert!(due.is_empty(), "{due:?}");
}

#[tokio::test]
async fn a_fact_is_valid_from_the_earlier_of_client_time_and_receipt() {
    let s = Store::new();
    let ahead = s
        .send("a", 3600, stop(StopOutcome::Completed, "fast clock"))
        .await;
    let behind = s
        .send("b", -3600, stop(StopOutcome::Completed, "slow clock"))
        .await;

    let valid = |recorded: &Recorded| {
        let id = stored_fact(recorded).unwrap();
        let engine = &s.engine;
        async move { engine.get_fact(id).await.unwrap().t_valid.unwrap() }
    };
    assert_eq!(valid(&ahead).await, t0(), "never later than its receipt");
    assert_eq!(valid(&behind).await, t0() - Duration::hours(1));
}

#[tokio::test]
async fn a_sensitive_path_makes_a_stub() {
    let s = Store::new();
    let cases = [
        ("file", tool(&["/work/fixture/.env"], None)),
        ("token", tool(&["~/.ssh/id_rsa"], None)),
        ("relative", tool(&[".env"], Some("/work/fixture"))),
        ("ordinary", tool(&["/work/fixture/main.rs"], None)),
    ];
    for (n, (name, (content, cwd))) in cases.into_iter().enumerate() {
        let delivery = delivery(&format!("e{n}"), 0);
        let record = NeutralRecord {
            cwd,
            ..record("s", Actor::Main, content)
        };
        s.engine
            .record_lifecycle_event(&delivery, Ok(record), &[])
            .await
            .unwrap_or_else(|e| panic!("{name}: {e}"));
    }

    let payloads: Vec<Value> = s.captured().await.into_iter().map(|e| e.payload).collect();
    for payload in &payloads[..3] {
        assert!(
            payload["input"].get("sensitive_path").is_some(),
            "{payload}"
        );
        assert!(
            payload["result"].is_null(),
            "a stub keeps no result: {payload}"
        );
        assert_eq!(payload["outcome"], "success", "a stub keeps its outcome");
        assert_eq!(payload["tool"], "Read");
    }
    assert_eq!(
        payloads[3]["input"],
        json!({ "file_path": "/work/fixture/main.rs" })
    );
    assert_eq!(payloads[3]["result"], "contents");
    let (_dir, db) = s.close().await;
    assert_eq!(read_redaction_counts(&db).unwrap().stubbed, 3);
}

#[tokio::test]
async fn a_quarantine_holds_metadata_only() {
    let s = Store::new();
    let failure = ParseFailure {
        class: ParseClass::NotJson,
        line: 3,
        column: 14,
    };
    let recorded = s
        .engine
        .record_lifecycle_event(&delivery("q1", 0), Err(BodyFault::Parse(failure)), &[])
        .await
        .unwrap();
    assert_eq!(recorded, Recorded::Quarantined);

    let again = s
        .engine
        .record_lifecycle_event(&delivery("q1", 0), Err(BodyFault::Parse(failure)), &[])
        .await
        .unwrap();
    assert_eq!(again, Recorded::Duplicate);
    assert!(s.events().await.is_empty(), "nothing of it is stored");
    let (_dir, db) = s.close().await;
    assert_eq!(read_quarantined(&db).unwrap(), 1);
    let record: String = Connection::open(&db)
        .unwrap()
        .query_row(
            "SELECT quarantine FROM lifecycle_receipts WHERE event_id = 'q1'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(
        serde_json::from_str::<Value>(&record).unwrap(),
        json!({
            "client_time": "2026-11-21T09:00:00Z",
            "harness": "claude-code",
            "size": 100,
            "error": { "class": "not_json", "line": 3, "column": 14 },
        })
    );
}

#[tokio::test]
async fn an_identifier_holding_a_machine_token_is_refused() {
    let s = Store::new();
    let held = format!("a-{}", token());
    let refused =
        |recorded: Recorded| assert!(matches!(recorded, Recorded::Refused(_)), "{recorded:?}");

    refused(
        s.engine
            .record_lifecycle_event(
                &delivery(&held, 0),
                Ok(record("s", Actor::Main, prompt("x"))),
                &[],
            )
            .await
            .unwrap(),
    );
    refused(
        s.engine
            .record_lifecycle_event(
                &delivery("b", 0),
                Ok(record(&held, Actor::Main, prompt("x"))),
                &[],
            )
            .await
            .unwrap(),
    );
    let agent = Actor::Subagent {
        id: Some(held.clone()),
        kind: None,
    };
    refused(
        s.engine
            .record_lifecycle_event(&delivery("c", 0), Ok(record("s", agent, prompt("x"))), &[])
            .await
            .unwrap(),
    );
    refused(
        s.engine
            .record_lifecycle_event(
                &delivery(&held, 0),
                Err(BodyFault::Parse(ParseFailure {
                    class: ParseClass::NotJson,
                    line: 1,
                    column: 1,
                })),
                &[],
            )
            .await
            .unwrap(),
    );

    assert!(s.events().await.is_empty(), "no event was stored");
    let (_dir, db) = s.close().await;
    assert_eq!(sql_i64(&db, "SELECT COUNT(*) FROM lifecycle_receipts"), 0);
}

#[tokio::test]
async fn a_resend_after_reopen_has_no_second_effect() {
    let s = Store::new();
    let (call, _) = tool(&["/work/fixture/main.rs"], None);
    for (id, content) in [("a", stop(StopOutcome::Completed, "answer")), ("b", call)] {
        s.send(id, 0, content).await;
    }
    let (dir, db) = s.close().await;
    let before = (
        sql_i64(&db, "SELECT COUNT(*) FROM events"),
        sql_i64(&db, "SELECT COUNT(*) FROM facts"),
        sql_i64(&db, "SELECT SUM(occurrence_count) FROM activities"),
        sql_i64(&db, "SELECT main_turns FROM lifecycle_segments"),
        read_redaction_counts(&db).unwrap().redacted,
    );

    let engine = MemoryEngine::builder(DIM).path(&db).build().unwrap();
    let (call, _) = tool(&["/work/fixture/main.rs"], None);
    for (id, content) in [("a", stop(StopOutcome::Completed, "answer")), ("b", call)] {
        let again = engine
            .record_lifecycle_event(&delivery(id, 0), Ok(record("s", Actor::Main, content)), &[])
            .await
            .unwrap();
        assert_eq!(again, Recorded::Duplicate, "{id}");
    }
    let mut engine = engine;
    engine.close().await.unwrap();

    let after = (
        sql_i64(&db, "SELECT COUNT(*) FROM events"),
        sql_i64(&db, "SELECT COUNT(*) FROM facts"),
        sql_i64(&db, "SELECT SUM(occurrence_count) FROM activities"),
        sql_i64(&db, "SELECT main_turns FROM lifecycle_segments"),
        read_redaction_counts(&db).unwrap().redacted,
    );
    assert_eq!(after, before);
    drop(dir);
}

#[tokio::test]
async fn an_ignored_tool_is_stored_with_no_activity() {
    let s = Store::new();
    let ignored = Content::ToolUse {
        tool: "prettier".into(),
        input: json!({ "file_path": "/work/fixture/main.rs" }),
        result: Some("formatted".into()),
        outcome: ToolOutcome::Success,
        paths: vec!["/work/fixture/main.rs".into()],
        call: None,
        dedup_window_secs: None,
    };

    let recorded = s.send("a", 0, ignored).await;

    assert!(matches!(recorded, Recorded::Stored { fact: None }));
    let events = s.captured().await;
    assert_eq!(events.len(), 1);
    assert_eq!(events[0].event_type, EventType::ToolCall);
    let (_dir, db) = s.close().await;
    assert_eq!(sql_i64(&db, "SELECT COUNT(*) FROM activities"), 0);
}

#[tokio::test]
async fn chrono_era_prompt_receipt() {
    use sha2::{Digest, Sha256};

    let seed = include_str!("../fuzz/seeds/lifecycle_event/user-prompt-submit");
    let parts: Vec<_> = seed.splitn(11, '\0').collect();
    let body: Value = serde_json::from_str(parts[10]).unwrap();
    let store = Store::new();
    let mut delivery = delivery(parts[0], 0);
    delivery.time = parts[1].parse().unwrap();
    delivery.received_at = "2026-11-21T17:40:15.123400Z".parse().unwrap();
    delivery.seq = parts[2].parse().unwrap();
    delivery.client_version = parts[4].into();
    delivery.body_sha256 = Sha256::digest(parts[10].as_bytes()).into();
    delivery.body_size = parts[10].len() as u64;
    let record = record(
        body["session_id"].as_str().unwrap(),
        Actor::Main,
        prompt(body["prompt"].as_str().unwrap()),
    );
    store
        .engine
        .record_lifecycle_event(&delivery, Ok(record), &[])
        .await
        .unwrap();
    let events = store.captured().await;
    assert_eq!(events.len(), 1);
    assert_eq!(events[0].payload["event_id"], "1795282815-000001-1634077");
    assert_eq!(events[0].payload["time"], "2026-11-21T17:40:15Z");
    let receipt: (String, String) = Connection::open(&store.db)
        .unwrap()
        .query_row(
            "SELECT received_at, lower(hex(body_sha256)) FROM lifecycle_receipts",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap();
    assert_eq!(receipt.0, "2026-11-21T17:40:15.123400Z");
    assert_eq!(
        receipt.1,
        "11865059207980545b9849e21628a8cbc85b958cdf894f3f51942e54284737aa"
    );
}

// ── The first pass over the stored prompts (#1352) ──────────────────────────

/// The kept prompts as rows: event, scope, machine, session, date, text.
fn prompt_rows(db: &std::path::Path) -> Vec<(i64, i64, String, String, String, String)> {
    let conn = Connection::open(db).unwrap();
    let mut stmt = conn
        .prepare("SELECT event_id, scope_id, machine, session_id, at, content FROM prompts ORDER BY event_id")
        .unwrap();
    stmt.query_map([], |r| {
        Ok((
            r.get(0)?,
            r.get(1)?,
            r.get(2)?,
            r.get(3)?,
            r.get(4)?,
            r.get(5)?,
        ))
    })
    .unwrap()
    .collect::<rusqlite::Result<_>>()
    .unwrap()
}

/// As an older release left the store: the events, and no kept prompt.
fn forget_the_rows(db: &std::path::Path) {
    Connection::open(db)
        .unwrap()
        .execute("DELETE FROM prompts", [])
        .unwrap();
}

/// The history is indexed once: the rows are those a live capture made, a second run adds
/// nothing, and a dry run counts what the write then writes.
#[tokio::test]
async fn the_history_is_indexed_once() {
    let s = Store::new();
    s.send("a", 0, prompt("why does the login test fail on main?"))
        .await;
    s.send("b", 1, prompt("yes")).await;
    s.send(
        "c",
        2,
        prompt("<!-- a template wrote this prompt, not a person -->"),
    )
    .await;
    s.send_as(
        "d",
        3,
        subagent(),
        prompt("a subagent's start is never a kept prompt"),
    )
    .await;
    s.send(
        "e",
        4,
        prompt("please rerun the heron suite and tell me what fails"),
    )
    .await;
    let live = prompt_rows(&s.db);
    assert_eq!(live.len(), 2);
    forget_the_rows(&s.db);

    let dry = s.engine.index_stored_prompts(true).await.unwrap();
    assert_eq!((dry.events, dry.kept, dry.dry_run), (4, 2, true));
    assert_eq!(prompt_rows(&s.db).len(), 0);
    let written = s.engine.index_stored_prompts(false).await.unwrap();
    assert_eq!(
        (
            written.events,
            written.kept,
            &written.skipped,
            &written.openings
        ),
        (dry.events, dry.kept, &dry.skipped, &dry.openings)
    );
    assert_eq!(written.skipped["too_short"], 1);
    assert_eq!(written.skipped["comment"], 1);
    assert_eq!(written.openings["comment"], 1);
    assert_eq!(written.sources["lifecycle"], 4);
    assert_eq!(prompt_rows(&s.db), live);

    // A second run walks only what has no row, and adds nothing.
    let again = s.engine.index_stored_prompts(false).await.unwrap();
    assert_eq!((again.events, again.kept), (2, 0));
    assert_eq!(prompt_rows(&s.db), live);
}

/// A run that stopped after some rows continues: the result is the uninterrupted one.
#[tokio::test]
async fn a_stopped_index_run_continues() {
    let s = Store::new();
    for n in 0..5 {
        let text = format!("please look at the heron case number {n} again");
        s.send(&format!("p{n}"), n, prompt(&text)).await;
    }
    let live = prompt_rows(&s.db);
    assert_eq!(live.len(), 5);
    // As a run stopped after the first two events: their rows are there, the others are not.
    Connection::open(&s.db)
        .unwrap()
        .execute("DELETE FROM prompts WHERE event_id > ?1", [live[1].0])
        .unwrap();
    let report = s.engine.index_stored_prompts(false).await.unwrap();
    assert_eq!((report.events, report.kept), (3, 3));
    assert_eq!(prompt_rows(&s.db), live);
}

/// A prompt stored before a name was listed is kept with the name hidden; the event is not
/// changed.
#[tokio::test]
async fn a_stored_prompt_is_redacted_again_with_todays_list() {
    let s = Store::new();
    s.send(
        "a",
        0,
        prompt("ask merlincorp why the kestrel survey is late"),
    )
    .await;
    forget_the_rows(&s.db);
    let (dir, db) = s.close().await;
    let engine = MemoryEngine::builder(DIM)
        .path(&db)
        .denylist(vec!["merlincorp".to_owned()])
        .build()
        .unwrap();
    let report = engine.index_stored_prompts(false).await.unwrap();
    assert_eq!(report.kept, 1);
    let rows = prompt_rows(&db);
    assert_eq!(
        rows[0].5,
        "ask [REDACTED:denylist] why the kestrel survey is late"
    );
    let stored: String = Connection::open(&db)
        .unwrap()
        .query_row(
            "SELECT payload FROM events WHERE id = ?1",
            [rows[0].0],
            |r| r.get(0),
        )
        .unwrap();
    assert!(
        stored.contains("merlincorp"),
        "the event keeps what it held"
    );
    drop(dir);
}

/// An event with a malformed payload, no text, or the root scope is counted and skipped.
#[tokio::test]
async fn malformed_textless_and_root_events_are_counted_and_skipped() {
    let s = Store::new();
    s.send("a", 0, prompt("why does the login test fail on main?"))
        .await;
    forget_the_rows(&s.db);
    let conn = Connection::open(&s.db).unwrap();
    let add = |payload: &str, scope: i64| {
        conn.execute(
            "INSERT INTO events (timestamp, event_type, payload, source, session_id, scope_id)
             VALUES ('2026-11-21T09:00:00Z', 'Interaction', ?1, 'lifecycle', 's', ?2)",
            rusqlite::params![payload, scope],
        )
        .unwrap();
    };
    let text = "this prompt has words enough to be kept";
    add("not json", 2);
    add(r#"{"kind":"prompt","actor":"main","machine":"laptop"}"#, 2);
    add(
        &json!({"kind":"prompt","actor":"main","machine":"laptop","prompt":text}).to_string(),
        1,
    );
    add(
        &json!({"kind":"prompt","actor":"main","prompt":text}).to_string(),
        2,
    );
    drop(conn);

    let report = s.engine.index_stored_prompts(false).await.unwrap();
    assert_eq!((report.events, report.kept), (5, 1));
    let skipped: Vec<(&str, usize)> = report
        .skipped
        .iter()
        .map(|(k, n)| (k.as_str(), *n))
        .collect();
    assert_eq!(
        skipped,
        [
            ("incomplete", 1),
            ("malformed", 1),
            ("no_text", 1),
            ("root_scope", 1)
        ]
    );
    assert_eq!(prompt_rows(&s.db).len(), 1);
}

/// A prompt forgotten or erased before the pass stays out of it.
#[tokio::test]
async fn a_forgotten_or_erased_prompt_stays_out_of_the_index() {
    let s = Store::new();
    s.send("a", 0, prompt("a prompt typed by mistake, to forget"))
        .await;
    s.send("b", 1, prompt("a prompt to take out for good"))
        .await;
    s.send("c", 2, prompt("a prompt that nobody blocked at all"))
        .await;
    let live = prompt_rows(&s.db);
    let conn = Connection::open(&s.db).unwrap();
    // What a forget and an erasure leave: a tombstone on the text. The rows are gone, as after
    // an older release's export.
    for row in &live[..2] {
        conn.execute(
            "INSERT INTO fact_tombstones (content_hash, forgotten_at)
             SELECT content_hash, '2026-11-22T00:00:00Z' FROM prompts WHERE event_id = ?1",
            [row.0],
        )
        .unwrap();
    }
    drop(conn);
    forget_the_rows(&s.db);

    let report = s.engine.index_stored_prompts(false).await.unwrap();
    assert_eq!((report.kept, report.skipped["blocked"]), (1, 2));
    assert_eq!(prompt_rows(&s.db), live[2..]);
}

/// A prompt erased before its name was listed stays out: the erasure names the text as it was
/// kept then, and today's redaction gives another.
#[tokio::test]
async fn a_prompt_erased_before_its_name_was_listed_stays_out() {
    let s = Store::new();
    s.send(
        "a",
        0,
        prompt("ask merlincorp why the kestrel survey is late"),
    )
    .await;
    s.send("b", 1, prompt("tell merlincorp the kestrel count is done"))
        .await;
    let live = prompt_rows(&s.db);
    s.engine
        .erase(&memory_engine::types::EraseTarget::Prompt(live[0].0))
        .await
        .unwrap();
    forget_the_rows(&s.db);
    let (dir, db) = s.close().await;
    let engine = MemoryEngine::builder(DIM)
        .path(&db)
        .denylist(vec!["merlincorp".to_owned()])
        .build()
        .unwrap();
    let report = engine.index_stored_prompts(false).await.unwrap();
    assert_eq!((report.kept, report.skipped["blocked"]), (1, 1));
    let rows = prompt_rows(&db);
    assert_eq!(rows.len(), 1);
    assert_eq!(
        rows[0].5,
        "tell [REDACTED:denylist] the kestrel count is done"
    );
    // The erasure's block is matched by the event's own text: nothing is unaccounted for.
    assert_eq!((report.blocks, report.unmatched_blocks), (1, 0));
    // A block whose text no stored prompt gives is counted, in a dry run too.
    Connection::open(&db)
        .unwrap()
        .execute(
            "INSERT INTO fact_tombstones (content_hash, forgotten_at)
             VALUES ('0123456789abcdef0123456789abcdef', '2026-11-22T00:00:00Z')",
            [],
        )
        .unwrap();
    let dry = engine.index_stored_prompts(true).await.unwrap();
    assert_eq!((dry.blocks, dry.unmatched_blocks), (2, 1));
    drop(dir);
}

/// A history longer than one batch is walked whole, every event once.
#[tokio::test]
async fn a_history_longer_than_a_batch_is_walked_whole() {
    let s = Store::new();
    s.send("a", 0, prompt("why does the login test fail on main?"))
        .await;
    let scope = prompt_rows(&s.db)[0].1;
    forget_the_rows(&s.db);
    let conn = Connection::open(&s.db).unwrap();
    let more = 2 * memory_engine::prompts::INDEX_BATCH + 50;
    for n in 0..more {
        let text = format!("please look at the heron case number {n} again");
        let payload =
            json!({"kind":"prompt","actor":"main","machine":"laptop","prompt":text}).to_string();
        conn.execute(
            "INSERT INTO events (timestamp, event_type, payload, source, session_id, scope_id)
             VALUES ('2026-11-21T09:00:00Z', 'Interaction', ?1, 'lifecycle', 's', ?2)",
            rusqlite::params![payload, scope],
        )
        .unwrap();
    }
    drop(conn);
    let dry = s.engine.index_stored_prompts(true).await.unwrap();
    assert_eq!((dry.events, dry.kept), (more + 1, more + 1));
    let written = s.engine.index_stored_prompts(false).await.unwrap();
    assert_eq!(
        (written.events, written.kept, written.bytes),
        (dry.events, dry.kept, dry.bytes)
    );
    assert_eq!(prompt_rows(&s.db).len(), more + 1);
    assert_eq!(
        s.engine.index_stored_prompts(false).await.unwrap().events,
        0
    );
}

/// #1394: a harness's continuation summary that an older import stored as a prompt is counted
/// and not kept, and its event stays as it was.
#[tokio::test]
async fn a_continuation_summary_is_not_indexed_and_its_event_stays() {
    let s = Store::new();
    s.send("a", 0, prompt("why does the login test fail on main?"))
        .await;
    let scope = prompt_rows(&s.db)[0].1;
    forget_the_rows(&s.db);
    let summary = "This session is being continued from a previous conversation that ran out of \
                   context. The summary below covers the earlier portion of the conversation.";
    let payload =
        json!({"kind":"prompt","actor":"main","machine":"laptop","prompt":summary}).to_string();
    let conn = Connection::open(&s.db).unwrap();
    conn.execute(
        "INSERT INTO events (timestamp, event_type, payload, source, session_id, scope_id)
         VALUES ('2026-11-21T09:00:00Z', 'Interaction', ?1, 'backfill', 's', ?2)",
        rusqlite::params![payload, scope],
    )
    .unwrap();
    let report = s.engine.index_stored_prompts(false).await.unwrap();
    assert_eq!((report.events, report.kept), (2, 1));
    assert_eq!(report.skipped["continuation"], 1);
    assert_eq!(prompt_rows(&s.db).len(), 1);
    let stored: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM events WHERE payload = ?1",
            [&payload],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(stored, 1, "the event keeps the text");
}
