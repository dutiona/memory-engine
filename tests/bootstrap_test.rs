//! The import of Claude Code session logs into an embedded store (#1172): what becomes a memory, what
//! a dry run says, and what a second run, a grown log, a fork, an edit and an older release's marker
//! do. That it makes the facts the backfill route makes is tested beside the route
//! (`crates/memory-engine-mcp/tests/backfill_upload.rs`).

#![allow(clippy::unwrap_used)] // test code: panic-on-unwrap is the intended failure signal (#725)

use std::path::Path;

use memory_engine::bootstrap::{BootstrapReport, FileOutcome, FileReport, MACHINE};
use memory_engine::inspect_types::ReplayFilter;
use memory_engine::types::{
    AddFactOptions, AddFactRequest, Duration, EventType, Fact, FactType, NewEvent, Timestamp,
};
use memory_engine::{BootstrapConfig, MemoryEngine, ResumeConfig};
use serde_json::{Value, json};

fn engine() -> MemoryEngine {
    MemoryEngine::builder(4).build().unwrap()
}

fn config() -> BootstrapConfig {
    BootstrapConfig {
        scope: Some("project:demo".into()),
        ..BootstrapConfig::default()
    }
}

/// An entry of session `session`: `kind` is `user` or `assistant`, `second` its time.
fn entry(session: &str, kind: &str, uuid: &str, second: u32, message: &Value) -> String {
    json!({
        "type": kind, "uuid": uuid, "sessionId": session, "cwd": "/work/demo",
        "timestamp": format!("2026-03-19T10:00:{second:02}Z"), "message": message,
    })
    .to_string()
}

/// A turn: a prompt and its final message. Its entries are named after `turn`.
fn turn(session: &str, turn: u32, prompt: &str, answer: &str) -> String {
    let user = json!({ "role": "user", "content": prompt });
    let assistant = json!({
        "id": format!("m-{turn}"), "role": "assistant", "stop_reason": "end_turn",
        "content": [{ "type": "text", "text": answer }],
    });
    format!(
        "{}\n{}\n",
        entry(session, "user", &format!("u-{turn}"), turn * 2, &user),
        entry(
            session,
            "assistant",
            &format!("a-{turn}"),
            turn * 2 + 1,
            &assistant
        ),
    )
}

/// The log of one session of `turns` turns, `answer <n>` each.
fn log(session: &str, turns: u32) -> String {
    (0..turns)
        .map(|n| turn(session, n, &format!("prompt {n}"), &format!("answer {n}")))
        .collect()
}

fn write(dir: &Path, name: &str, body: &str) {
    let path = dir.join(name);
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, body).unwrap();
}

async fn import(engine: &MemoryEngine, dir: &Path, config: &BootstrapConfig) -> BootstrapReport {
    engine.bootstrap_directory(dir, config).await.unwrap()
}

/// The report of a run over one file.
async fn import_one(engine: &MemoryEngine, dir: &Path, config: &BootstrapConfig) -> FileReport {
    let mut files = import(engine, dir, config).await.files;
    assert_eq!(files.len(), 1, "{files:?}");
    files.remove(0)
}

async fn facts(engine: &MemoryEngine) -> Vec<Fact> {
    let mut facts = engine.list_active_facts(None).await.unwrap();
    facts.sort_by(|a, b| a.content.cmp(&b.content));
    facts
}

async fn texts(engine: &MemoryEngine) -> Vec<String> {
    facts(engine).await.into_iter().map(|f| f.content).collect()
}

async fn event_count(engine: &MemoryEngine) -> usize {
    engine
        .replay_events(&ReplayFilter::default())
        .await
        .unwrap()
        .len()
}

#[tokio::test]
async fn a_turns_final_message_is_one_episodic_memory_of_its_date() {
    let dir = tempfile::tempdir().unwrap();
    write(dir.path(), "p/s1.jsonl", &log("s1", 1));
    let engine = engine();
    let report = import_one(&engine, dir.path(), &config()).await;
    assert_eq!(report.file, "p/s1.jsonl");
    assert_eq!((report.events, report.memories.len()), (2, 1));

    let fact = facts(&engine).await.remove(0);
    let at = Timestamp::from_ymd_hms(2026, 3, 19, 10, 0, 1).unwrap();
    assert_eq!(fact.content, "answer 0");
    assert_eq!(fact.fact_type, FactType::Episodic);
    assert_eq!((fact.t_created, fact.t_valid), (at, Some(at)));
    assert_eq!(fact.metadata["machine"], MACHINE);
    assert_eq!(
        Some(fact.scope_id),
        engine.resolve_scope_path("project:demo"),
        "filed under the scope given"
    );
}

/// Where the library files whatever names no scope, and where a session start without one looks.
#[tokio::test]
async fn without_a_scope_the_memories_are_at_the_root() {
    let dir = tempfile::tempdir().unwrap();
    write(dir.path(), "s1.jsonl", &log("s1", 1));
    let engine = engine();
    import(&engine, dir.path(), &BootstrapConfig::default()).await;
    let start = engine
        .resume_context(&ResumeConfig::default())
        .await
        .unwrap();
    assert_eq!(start.recent[0].content, "answer 0");
}

/// #1359: imported memories have the date of their message. They took the ten places of the
/// reminders, the oldest first, at every session.
#[tokio::test]
async fn imported_memories_leave_the_reminders_their_place() {
    let dir = tempfile::tempdir().unwrap();
    write(dir.path(), "s1.jsonl", &log("s1", 14));
    let engine = engine();
    let now = Timestamp::now();
    for (text, days) in [("renew the certificate", 2), ("water the plants", 1)] {
        let request = AddFactRequest {
            content: text.into(),
            fact_type: FactType::Semantic,
            source_event_id: None,
            scope: None,
            opts: Some(AddFactOptions {
                t_created: Some(now - Duration::days(30)),
                t_valid: Some(now - Duration::days(days)),
                ..AddFactOptions::default()
            }),
        };
        engine.add_fact_deferred(&request).await.unwrap();
    }
    import(&engine, dir.path(), &BootstrapConfig::default()).await;
    let texts =
        |facts: &[Fact]| -> Vec<String> { facts.iter().map(|f| f.content.clone()).collect() };
    let newest: Vec<String> = (4..14).rev().map(|n| format!("answer {n}")).collect();
    for shown_before in [false, true, true] {
        let start = engine
            .resume_context(&ResumeConfig::default())
            .await
            .unwrap();
        let mut due = texts(&start.due);
        if shown_before {
            due.reverse(); // among those already shown, the latest is first
        }
        assert_eq!(due, ["renew the certificate", "water the plants"]);
        assert_eq!(texts(&start.recent), newest);
    }
}

/// The old importer cut every fact to its first 2,000 bytes.
#[tokio::test]
async fn a_long_final_message_is_stored_whole() {
    let dir = tempfile::tempdir().unwrap();
    let long = format!("{}, and the conclusion.", "a finding ".repeat(500));
    write(
        dir.path(),
        "s1.jsonl",
        &turn("s1", 0, "Look into it.", &long),
    );
    let engine = engine();
    import(&engine, dir.path(), &config()).await;
    assert_eq!(texts(&engine).await, [long]);
}

#[tokio::test]
async fn a_task_notification_makes_no_fact() {
    let dir = tempfile::tempdir().unwrap();
    let notice = json!({
        "type": "user", "uuid": "n1", "sessionId": "s1", "timestamp": "2026-03-19T10:00:00Z",
        "origin": { "kind": "task-notification" },
        "message": { "role": "user", "content": "<task-notification>done</task-notification>" },
    });
    write(dir.path(), "s1.jsonl", &format!("{notice}\n"));
    let engine = engine();
    let report = import_one(&engine, dir.path(), &config()).await;
    assert_eq!(report.census["skipped"]["task-notification"], 1);
    assert_eq!((report.events, event_count(&engine).await), (0, 0));
}

#[tokio::test]
async fn a_dry_run_writes_nothing_and_says_what_the_write_stores() {
    let dir = tempfile::tempdir().unwrap();
    write(dir.path(), "a/s1.jsonl", &log("s1", 2));
    write(
        dir.path(),
        "b/s2.jsonl",
        &turn("s2", 9, "Another.", "Another answer."),
    );
    let engine = engine();
    let dry = BootstrapConfig {
        dry_run: true,
        ..config()
    };
    let mut preview = import(&engine, dir.path(), &dry).await;
    assert_eq!(
        (facts(&engine).await.len(), event_count(&engine).await),
        (0, 0)
    );
    assert_eq!(
        preview.files[0].sample.len(),
        2,
        "the prompts, for a reader to check"
    );

    let written = import(&engine, dir.path(), &config()).await;
    for file in &mut preview.files {
        file.sample.clear();
    }
    assert_eq!(
        preview, written,
        "files that share no entry preview exactly"
    );
    assert_eq!((written.totals().events, written.totals().created), (6, 3));
    assert_eq!(event_count(&engine).await, 6);
}

/// A forked session's file repeats the entries it was forked from.
#[tokio::test]
async fn a_shared_entry_counts_in_both_previews_and_is_stored_once() {
    let dir = tempfile::tempdir().unwrap();
    write(dir.path(), "a.jsonl", &log("s1", 1));
    let fork =
        log("s1", 1).replace("\"s1\"", "\"s2\"") + &turn("s2", 1, "And then?", "The fork's own.");
    write(dir.path(), "b.jsonl", &fork);
    let engine = engine();
    let dry = BootstrapConfig {
        dry_run: true,
        ..config()
    };
    assert_eq!(import(&engine, dir.path(), &dry).await.totals().created, 3);
    let written = import(&engine, dir.path(), &config()).await;
    assert_eq!(written.totals().created, 2);
    assert_eq!(written.files[1].known, 2);
    assert_eq!(texts(&engine).await, ["The fork's own.", "answer 0"]);
}

#[tokio::test]
async fn a_rerun_writes_nothing() {
    let dir = tempfile::tempdir().unwrap();
    write(dir.path(), "s1.jsonl", &log("s1", 2));
    let engine = engine();
    import(&engine, dir.path(), &config()).await;
    let again = import(&engine, dir.path(), &config()).await;
    assert_eq!((again.files[0].events, again.files[0].known), (0, 4));
    assert_eq!(again.totals().unchanged, 1);
    assert_eq!(
        (facts(&engine).await.len(), event_count(&engine).await),
        (2, 4)
    );
}

#[tokio::test]
async fn a_grown_transcript_adds_its_new_turns() {
    let dir = tempfile::tempdir().unwrap();
    write(dir.path(), "s1.jsonl", &log("s1", 1));
    let engine = engine();
    import(&engine, dir.path(), &config()).await;
    write(dir.path(), "s1.jsonl", &log("s1", 3));
    let grown = import_one(&engine, dir.path(), &config()).await;
    assert_eq!((grown.events, grown.known), (4, 2));
    assert_eq!(texts(&engine).await, ["answer 0", "answer 1", "answer 2"]);
}

/// Claude Code may be writing the log while it is read.
#[tokio::test]
async fn a_log_cut_mid_line_gains_its_last_turn_next_time() {
    let dir = tempfile::tempdir().unwrap();
    let whole = log("s1", 2);
    write(dir.path(), "s1.jsonl", &whole[..whole.len() - 20]);
    let engine = engine();
    let cut = import_one(&engine, dir.path(), &config()).await;
    assert_eq!(cut.census["malformed"], 1);
    assert_eq!(texts(&engine).await, ["answer 0"]);
    write(dir.path(), "s1.jsonl", &whole);
    import(&engine, dir.path(), &config()).await;
    assert_eq!(texts(&engine).await, ["answer 0", "answer 1"]);
}

/// Mark `session` as the releases that bootstrapped by keywords did.
async fn mark(engine: &MemoryEngine, session: &str) {
    let marker = NewEvent {
        timestamp: Timestamp::now(),
        event_type: EventType::SystemEvent,
        payload: json!({ "action": "bootstrap_session", "session_id": session }),
        source: "bootstrap".into(),
        session_id: Some(session.into()),
        scope_id: 1,
        origin_node_id: "bootstrap".into(),
        sequence_id: 0,
        created_at: None,
    };
    engine.ingest(&marker).await.unwrap();
}

/// The old importer marked a file under the first `sessionId` of any entry, those this one skips
/// included. `reprocess` passes the marker, and never what this import stored.
#[tokio::test]
async fn a_session_an_older_release_marked_is_left_out_unless_reprocessed() {
    let dir = tempfile::tempdir().unwrap();
    let opening = json!({ "type": "progress", "sessionId": "old" });
    write(
        dir.path(),
        "s1.jsonl",
        &format!("{opening}\n{}", log("s1", 1)),
    );
    write(
        dir.path(),
        "s2.jsonl",
        &turn("s2", 5, "New.", "A new session."),
    );
    let engine = engine();
    mark(&engine, "old").await;
    let report = import(&engine, dir.path(), &config()).await;
    assert_eq!(report.files[0].outcome, FileOutcome::OlderImport);
    assert_eq!(report.totals().older_imports, 1);
    assert_eq!(texts(&engine).await, ["A new session."]);

    let reprocess = BootstrapConfig {
        reprocess: true,
        ..config()
    };
    assert_eq!(
        import(&engine, dir.path(), &reprocess)
            .await
            .totals()
            .created,
        1
    );
    assert_eq!(
        import(&engine, dir.path(), &reprocess)
            .await
            .totals()
            .events,
        0
    );
}

/// As the older release did: the marker is the file's, a fork's own turns included.
#[tokio::test]
async fn a_fork_that_opens_with_a_marked_session_is_left_out_whole() {
    let dir = tempfile::tempdir().unwrap();
    write(
        dir.path(),
        "fork.jsonl",
        &(log("old", 1) + &turn("fork", 1, "Go on.", "Mine.")),
    );
    let engine = engine();
    mark(&engine, "old").await;
    let report = import_one(&engine, dir.path(), &config()).await;
    assert_eq!(report.outcome, FileOutcome::OlderImport);
    assert_eq!(texts(&engine).await, Vec::<String>::new());
}

#[tokio::test]
async fn an_edited_entry_refuses_its_file() {
    let dir = tempfile::tempdir().unwrap();
    write(dir.path(), "s1.jsonl", &log("s1", 1));
    let engine = engine();
    import(&engine, dir.path(), &config()).await;
    write(
        dir.path(),
        "s1.jsonl",
        &log("s1", 2).replace("answer 0", "edited"),
    );
    for dry_run in [true, false] {
        let config = BootstrapConfig {
            dry_run,
            ..config()
        };
        let report = import_one(&engine, dir.path(), &config).await;
        let why = "an entry changed since it was imported";
        assert_eq!(
            report.outcome,
            FileOutcome::Refused(why),
            "dry run: {dry_run}"
        );
    }
    assert_eq!(
        texts(&engine).await,
        ["answer 0"],
        "and none of its new turns"
    );
}

#[tokio::test]
async fn a_refused_file_is_counted_and_the_rest_go_on() {
    let dir = tempfile::tempdir().unwrap();
    write(dir.path(), "a.jsonl", "{\"no\":\"session\"}\n");
    write(dir.path(), "b.jsonl", &log("s1", 1));
    let engine = engine();
    let report = import(&engine, dir.path(), &config()).await;
    assert_eq!(report.files[0].outcome, FileOutcome::Refused("no session"));
    let sums = report.totals();
    assert_eq!((sums.files, sums.refused_files, sums.created), (1, 1, 1));
}

#[tokio::test]
async fn folders_are_walked_but_those_of_subagents() {
    let dir = tempfile::tempdir().unwrap();
    write(dir.path(), "p/s1.jsonl", &log("s1", 1));
    write(
        dir.path(),
        "p/s1/subagents/agent-1.jsonl",
        &turn("s1", 7, "Sub.", "A subagent's."),
    );
    write(dir.path(), "p/notes.txt", "not a log");
    let report = import(&engine(), dir.path(), &config()).await;
    let names: Vec<_> = report.files.iter().map(|f| f.file.as_str()).collect();
    assert_eq!(names, ["p/s1.jsonl"]);
}

/// A key the built-in rules know and a name only the author's list knows, in every text a log holds.
#[tokio::test]
async fn planted_secrets_reach_no_table_and_no_report() {
    const KEY: &str = "AKIAIOSFODNN7EXAMPLE";
    const NAME: &str = "Zanzibarquill";
    let secret = format!("{KEY} of {NAME}");
    let dir = tempfile::tempdir().unwrap();
    let call = json!({
        "id": "m-c", "role": "assistant", "stop_reason": "tool_use",
        "content": [{ "type": "tool_use", "id": "t1", "name": "Grep", "input": { "pattern": secret } }],
    });
    let result = json!({
        "role": "user", "content": [{ "type": "tool_result", "tool_use_id": "t1", "content": secret }],
    });
    let body = [
        turn("s1", 0, &secret, &format!("Found {secret}.")),
        entry("s1", "assistant", "c1", 20, &call) + "\n",
        entry("s1", "user", "r1", 21, &result) + "\n",
    ]
    .concat()
    .replace("/work/demo", &format!("/work/{NAME}"));
    write(dir.path(), &format!("-work-{NAME}/s1.jsonl"), &body);

    let db = tempfile::tempdir().unwrap();
    let path = db.path().join("memory.db");
    let mut engine = MemoryEngine::builder(4)
        .denylist(vec![NAME.into()])
        .path(&path)
        .build()
        .unwrap();
    for dry_run in [true, false] {
        let config = BootstrapConfig {
            dry_run,
            ..config()
        };
        let report = import_one(&engine, dir.path(), &config).await;
        assert_eq!(report.outcome, FileOutcome::Imported);
        assert_eq!(report.events, 3);
        assert!(report.redacted >= 8, "{}", report.redacted);
        let shown = serde_json::to_string(&report).unwrap();
        assert!(shown.contains("[REDACTED:denylist]"), "{shown}");
        for planted in [KEY, NAME] {
            assert!(!shown.contains(planted), "{planted} in {shown}");
        }
    }
    engine.close().await.unwrap();
    for file in std::fs::read_dir(db.path()).unwrap() {
        let file = file.unwrap().path();
        let bytes = std::fs::read(&file).unwrap();
        for planted in [KEY, NAME] {
            let found = bytes
                .windows(planted.len())
                .any(|w| w == planted.as_bytes());
            assert!(!found, "{planted} in {}", file.display());
        }
    }
}

/// A forget keeps its text out of every import, in any scope.
#[tokio::test]
async fn a_forgotten_text_stays_out() {
    let dir = tempfile::tempdir().unwrap();
    write(dir.path(), "s1.jsonl", &log("s1", 1));
    let engine = engine();
    import(&engine, dir.path(), &config()).await;
    let id = facts(&engine).await[0].id;
    let record = NewEvent {
        timestamp: Timestamp::now(),
        event_type: EventType::MemoryOp,
        payload: json!({}),
        source: "test".into(),
        session_id: None,
        scope_id: 1,
        origin_node_id: "test".into(),
        sequence_id: 0,
        created_at: None,
    };
    let homes = ["project:demo".to_owned()];
    engine
        .forget_fact(id, &homes, "wrong", "unscoped:test", &record)
        .await
        .unwrap();

    write(dir.path(), "s1.jsonl", "");
    write(dir.path(), "s2.jsonl", &turn("s2", 3, "Again?", "answer 0"));
    let report = import(&engine, dir.path(), &config()).await;
    assert_eq!((report.totals().created, report.totals().blocked), (0, 1));
    assert_eq!(texts(&engine).await, Vec::<String>::new());
}
