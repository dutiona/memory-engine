//! The engine's backfill import (#1026): `MemoryEngine::import_backfill` applies an upload's
//! neutral items under the capture contract in one transaction, or rolls it back. The readers
//! and the route have their own tests; this is what the engine decides.
#![allow(clippy::unwrap_used)] // test code: panic-on-unwrap is the intended failure signal (#725)

use std::path::PathBuf;

use memory_engine::MemoryEngine;
use memory_engine::error::MemoryError;
use memory_engine::inspect::ReplayFilter;
use memory_engine::read_redaction_counts;
use memory_engine::types::lifecycle::{
    Actor, BackfillEventSample, BatchMode, Content, Delivery, FactPreview, ImportEvent, ImportItem,
    ImportMemory, ImportOutcome, Imported, MemoryItem, NeutralRecord, Recorded, StopOutcome,
    ToolOutcome, Upload,
};
use memory_engine::types::{Duration, Timestamp};
use memory_engine::types::{Event, FactType, NewEvent};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

const DIM: usize = 4;
const HOME: &str = "user:alice/project:p";
const SESSION: &str = "52c6c7b7-c890-43ec-81a5-a1cf99d3cc84";

fn at(secs: i64) -> Timestamp {
    Timestamp::from_ymd_hms(2026, 3, 19, 10, 0, 0).unwrap() + Duration::seconds(secs)
}

fn received() -> Timestamp {
    Timestamp::from_ymd_hms(2026, 11, 21, 12, 0, 0).unwrap()
}

/// How long the owner takes to review a dry run before its write: the route's write is a second
/// request, received later than its dry run.
const fn review() -> Duration {
    Duration::minutes(10)
}

fn provenance(root: &str) -> Value {
    json!({ "facts": { "root": root }, "dropped": {}, "key": null, "rules": 1 })
}

fn upload(home: &str) -> Upload {
    Upload {
        machine: "laptop".into(),
        harness: "claude-code".into(),
        client_version: "0.1.0".into(),
        kind: "transcript".into(),
        source: "projects/-work-p/s.jsonl".into(),
        received_at: received(),
        home: home.into(),
        provenance: provenance("/work/p"),
        body_sha256: digest("the uploaded body"),
        census: json!({ "skipped": { "progress": 1 } }),
        copy: false,
    }
}

fn digest(text: &str) -> [u8; 32] {
    Sha256::digest(text.as_bytes()).into()
}

fn record(session: &str, actor: Actor, content: Content) -> NeutralRecord {
    NeutralRecord {
        session_id: session.into(),
        actor,
        cwd: Some("/work/p".into()),
        harness_version: Some("2.1.296".into()),
        content,
    }
}

/// An item `id` of `session` at `secs`, whose digest is that of its content.
fn item(id: &str, secs: i64, session: &str, actor: Actor, content: Content) -> ImportItem {
    ImportItem::Event(ImportEvent {
        event_id: id.into(),
        time: at(secs),
        seq: 0,
        body_sha256: digest(&format!("{content:?}{actor:?}")),
        body_size: 100,
        line: 1,
        record: record(session, actor, content),
    })
}

fn main_item(id: &str, secs: i64, content: Content) -> ImportItem {
    item(id, secs, SESSION, Actor::Main, content)
}

fn subagent() -> Actor {
    Actor::Subagent {
        id: Some("a3c91f2".into()),
        kind: None,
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

fn tool(input: Value, result: &str, paths: &[&str]) -> Content {
    Content::ToolUse {
        tool: "Bash".into(),
        input,
        result: Some(result.into()),
        outcome: ToolOutcome::Success,
        paths: paths.iter().map(|p| (*p).to_owned()).collect(),
        call: None,
        dedup_window_secs: Some(300),
    }
}

fn memory(id: &str, text: &str, time: Timestamp) -> ImportItem {
    ImportItem::Memory(ImportMemory {
        event_id: id.into(),
        body_sha256: digest(text),
        body_size: 64,
        item: MemoryItem {
            text: text.into(),
            fact_type: FactType::Procedural,
            importance: 0.6,
            time,
            metadata: json!({
                "source": "memory-dir", "file": "feedback_x.md", "name": "x",
                "description": "a rule", "memory_type": "feedback",
            }),
        },
    })
}

struct Store {
    _dir: tempfile::TempDir,
    db: PathBuf,
    engine: MemoryEngine,
}

impl Store {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("memory.db");
        let engine = MemoryEngine::builder(DIM).path(&db).build().unwrap();
        Self {
            _dir: dir,
            db,
            engine,
        }
    }

    async fn import(
        &self,
        upload: &Upload,
        items: Vec<ImportItem>,
        denylist: &[String],
        mode: BatchMode,
    ) -> Imported {
        self.engine
            .import_backfill(upload, items, denylist, mode)
            .await
            .unwrap()
    }

    /// A dry run of `items`, then their write under its preview, received `review()` later.
    async fn write(&self, upload: &Upload, items: &[ImportItem], denylist: &[String]) -> Imported {
        let dry = self
            .import(upload, items.to_vec(), denylist, BatchMode::DryRun)
            .await;
        let later = Upload {
            received_at: upload.received_at + review(),
            ..upload.clone()
        };
        let write = self
            .import(
                &later,
                items.to_vec(),
                denylist,
                BatchMode::Write {
                    preview: dry.preview,
                },
            )
            .await;
        assert!(write.committed, "{write:?}");
        write
    }

    async fn events(&self) -> Vec<Event> {
        let mut events = self
            .engine
            .replay_events(&ReplayFilter::default())
            .await
            .unwrap();
        events.retain(|e| e.source == "backfill");
        events
    }

    fn tables(&self) -> Vec<(String, Vec<String>)> {
        let conn = rusqlite::Connection::open(&self.db).unwrap();
        let names: Vec<String> = conn
            .prepare("SELECT name FROM sqlite_master WHERE type = 'table' ORDER BY name")
            .unwrap()
            .query_map([], |r| r.get(0))
            .unwrap()
            .map(Result::unwrap)
            .collect();
        names
            .into_iter()
            .map(|name| {
                let mut stmt = conn.prepare(&format!("SELECT * FROM \"{name}\"")).unwrap();
                let columns = stmt.column_count();
                let rows = stmt
                    .query_map([], |r| {
                        Ok((0..columns)
                            .map(|i| format!("{:?}", r.get_ref(i).unwrap()))
                            .collect::<Vec<_>>()
                            .join("|"))
                    })
                    .unwrap()
                    .map(Result::unwrap)
                    .collect();
                (name, rows)
            })
            .collect()
    }
}

fn outcomes(imported: &Imported) -> Vec<ImportOutcome> {
    imported.items.iter().map(|(o, _)| *o).collect()
}

fn an_upload() -> Vec<ImportItem> {
    vec![
        main_item("bf.1.p", 0, prompt("Add a flag.")),
        main_item(
            "bf.2.t0",
            5,
            tool(
                json!({ "command": "ls src" }),
                "cli.rs\nlib.rs",
                &["ls", "src"],
            ),
        ),
        main_item("bf.3.s", 9, stop(StopOutcome::Completed, "Added the flag.")),
        main_item("bf.4.c", 20, compact("The flag was added.")),
    ]
}

/// A dry run reports what the write of the same upload does, and changes nothing: no row, no
/// redaction counter, nothing in the scope cache.
#[tokio::test]
async fn a_dry_run_reports_what_a_write_does() {
    let s = Store::new();
    let upload = upload(HOME);
    let before = s.tables();
    let counts = read_redaction_counts(&s.db).unwrap();

    let dry = s.import(&upload, an_upload(), &[], BatchMode::DryRun).await;

    assert!(!dry.committed);
    assert_eq!(s.tables(), before, "no row written");
    assert_eq!(read_redaction_counts(&s.db).unwrap(), counts);
    assert_eq!(s.engine.resolve_scope_path(HOME), None, "the scope cache");
    assert_eq!(outcomes(&dry), [ImportOutcome::Stored; 4]);
    assert_eq!(dry.facts.len(), 2);

    let write = s
        .import(
            &upload,
            an_upload(),
            &[],
            BatchMode::Write {
                preview: dry.preview,
            },
        )
        .await;

    assert!(write.committed);
    assert_eq!(write.preview, dry.preview);
    assert_eq!(write.items, dry.items);
    assert_eq!(write.facts, dry.facts);
    assert!(s.engine.resolve_scope_path(HOME).is_some());
    assert_eq!(s.events().await.len(), 4);
}

/// Only a main-agent completed final message with text and a main-agent compaction summary
/// become memories (ADR-0020 §6); prompts, tool calls, API errors and subagents stay in the log.
#[tokio::test]
async fn only_main_completed_stops_and_main_compacts_become_facts() {
    let s = Store::new();
    let items = vec![
        main_item("bf.1.p", 0, prompt("a prompt")),
        main_item("bf.2.t0", 1, tool(json!({}), "a result", &[])),
        main_item("bf.3.s", 2, stop(StopOutcome::Completed, "a final message")),
        main_item("bf.4.s", 3, stop(StopOutcome::ApiError, "API Error: down")),
        main_item("bf.5.s", 4, stop(StopOutcome::Completed, "")),
        item(
            "bf.6.s",
            5,
            SESSION,
            subagent(),
            stop(StopOutcome::Completed, "sub"),
        ),
        item(
            "bf.7.c",
            6,
            SESSION,
            subagent(),
            compact("a subagent summary"),
        ),
        main_item("bf.8.c", 7, compact("a summary")),
    ];

    let write = s.write(&upload(HOME), &items, &[]).await;

    let made: Vec<(&str, &str, &str)> = write
        .facts
        .iter()
        .map(|f| (f.event_id.as_str(), f.capture, f.outcome))
        .collect();
    assert_eq!(
        made,
        [
            ("bf.3.s", "final_message", "created"),
            ("bf.8.c", "compaction_summary", "created")
        ]
    );
    let mut facts: Vec<String> = s
        .engine
        .list_active_facts(None)
        .await
        .unwrap()
        .into_iter()
        .map(|f| f.content)
        .collect();
    facts.sort();
    assert_eq!(facts, ["a final message", "a summary"]);
    assert_eq!(s.events().await.len(), 8, "every event is in the log");
}

/// An imported memory is as old as its event (ADR-0009 D2): created, last accessed and valid
/// from the event's time, never from the upload's.
#[tokio::test]
async fn imported_facts_are_backdated_to_their_event() {
    let s = Store::new();
    let items = vec![
        main_item("bf.1.s", 30, stop(StopOutcome::Completed, "an old message")),
        memory("bf.m.1", "an old rule", at(-86_400)),
    ];

    let write = s.write(&upload(HOME), &items, &[]).await;

    assert_eq!(write.facts[0].t_created, at(-86_400));
    assert_eq!(write.facts[1].t_created, at(30));
    for fact in s.engine.list_active_facts(None).await.unwrap() {
        let time = if fact.content == "an old rule" {
            at(-86_400)
        } else {
            at(30)
        };
        assert_eq!(
            (fact.t_created, fact.last_accessed, fact.t_valid),
            (time, time, Some(time)),
            "{}",
            fact.content
        );
    }
    let events = s.events().await;
    assert!(
        events
            .iter()
            .all(|e| e.created_at == Some(received() + review()) && e.timestamp < received())
    );
}

/// An item dated after its dry run's receipt (a clock running ahead) writes under that dry run's
/// preview (#1153): one dated between the dry run's and the write's receipts, one after both, as a
/// capture and as a memory. Each memory is valid from the earlier of its date and its write's
/// receipt.
#[tokio::test]
async fn a_future_dated_item_writes_under_its_dry_runs_preview() {
    let base = (received() - at(0)).whole_seconds();
    let items = vec![
        main_item(
            "bf.f.1",
            base + 300,
            stop(StopOutcome::Completed, "a message from a fast clock"),
        ),
        main_item(
            "bf.f.2",
            base + 3600,
            stop(StopOutcome::Completed, "a later message from a fast clock"),
        ),
        memory(
            "bf.f.m1",
            "a rule from a fast clock",
            received() + Duration::minutes(5),
        ),
        memory(
            "bf.f.m2",
            "a later rule from a fast clock",
            received() + Duration::hours(1),
        ),
    ];

    let s = Store::new();
    s.write(&upload(HOME), &items, &[]).await;

    let receipt = received() + review();
    let facts = s.engine.list_active_facts(None).await.unwrap();
    assert_eq!(facts.len(), 4);
    for fact in &facts {
        let date = if fact.content == "a message from a fast clock"
            || fact.content == "a rule from a fast clock"
        {
            received() + Duration::minutes(5)
        } else {
            received() + Duration::hours(1)
        };
        assert_eq!(
            (fact.t_created, fact.t_valid),
            (date, Some(date.min(receipt))),
            "{}",
            fact.content
        );
    }
}

/// A session captured live is authoritative from its first live event: the imported events at
/// or after it are dropped, the earlier ones kept as late events.
#[tokio::test]
async fn events_from_a_sessions_live_start_on_are_dropped() {
    let s = Store::new();
    let live = Delivery {
        machine: "laptop".into(),
        event_id: "1795282823-000001-1".into(),
        time: at(100),
        seq: 1,
        harness: "claude-code".into(),
        client_version: "0.1.0".into(),
        body_sha256: [1; 32],
        body_size: 10,
        received_at: received(),
        home: HOME.into(),
        provenance: provenance("/work/p"),
    };
    let recorded = s
        .engine
        .record_lifecycle_event(&live, Ok(record(SESSION, Actor::Main, prompt("live"))), &[])
        .await
        .unwrap();
    assert!(matches!(recorded, Recorded::Stored { .. }));
    let items = vec![
        main_item("bf.1.p", 50, prompt("before")),
        main_item("bf.2.p", 100, prompt("in the second, before by seq")),
        main_item("bf.3.s", 150, stop(StopOutcome::Completed, "after")),
        item(
            "bf.4.p",
            150,
            "another-session",
            Actor::Main,
            prompt("elsewhere"),
        ),
    ];

    let write = s.write(&upload(HOME), &items, &[]).await;

    assert_eq!(
        outcomes(&write),
        [
            ImportOutcome::Stored,
            ImportOutcome::Stored,
            ImportOutcome::LiveOverlap,
            ImportOutcome::Stored,
        ]
    );
    assert!(write.facts.is_empty(), "the overlap makes no memory");
    let since = &write.live_since[SESSION];
    assert_eq!((since.time, since.seq), (at(100), 1));
    assert_eq!(s.events().await.len(), 3);
}

/// The same upload again is all duplicates: no row, no reinforcement, no memory.
#[tokio::test]
async fn a_second_import_is_all_duplicates() {
    let s = Store::new();
    let mut items = an_upload();
    items.push(memory("bf.m.1", "a rule", at(-10)));
    s.write(&upload(HOME), &items, &[]).await;
    let before = s.tables();

    let again = s.write(&upload(HOME), &items, &[]).await;

    assert_eq!(outcomes(&again), [ImportOutcome::Duplicate; 5]);
    assert_eq!(again.facts, Vec::<FactPreview>::new());
    assert_eq!(s.tables(), before, "not even a reinforcement");
}

/// A forked or resumed session file repeats earlier entries under its own session ID: the same
/// key and digest meet them as duplicates, in one upload and across two.
#[tokio::test]
async fn a_repeated_entry_in_another_session_is_a_duplicate() {
    let s = Store::new();
    let first = main_item("bf.1.p", 0, prompt("Add a flag."));
    let forked = item(
        "bf.1.p",
        0,
        "a-forked-session",
        Actor::Main,
        prompt("Add a flag."),
    );

    let write = s
        .write(&upload(HOME), &[first.clone(), forked.clone()], &[])
        .await;
    assert_eq!(
        outcomes(&write),
        [ImportOutcome::Stored, ImportOutcome::Duplicate]
    );
    let again = s.write(&upload(HOME), &[forked], &[]).await;
    assert_eq!(outcomes(&again), [ImportOutcome::Duplicate]);
    assert_eq!(s.events().await.len(), 1);
}

/// A forgotten text stays absent when its source, or another file holding it, is uploaded again.
/// An import into a store of one's own may name no home (#1172): the root, as every write of the
/// library without a scope.
#[tokio::test]
async fn an_import_with_no_home_files_at_the_root() {
    let store = Store::new();
    let items = [
        main_item("e1", 0, stop(StopOutcome::Completed, "Shipped.")),
        memory("m1", "Write the test first.", at(5)),
    ];
    store.write(&upload(""), &items, &[]).await;
    let facts = store.engine.list_active_facts(None).await.unwrap();
    assert_eq!(facts.len(), 2);
    assert!(facts.iter().all(|f| f.scope_id == 1), "{facts:?}");
    assert!(store.events().await.iter().all(|e| e.scope_id == 1));
}

#[tokio::test]
async fn a_forgotten_text_is_blocked_on_reimport() {
    let s = Store::new();
    let items = vec![main_item(
        "bf.1.s",
        0,
        stop(StopOutcome::Completed, "forget me"),
    )];
    s.write(&upload(HOME), &items, &[]).await;
    let id = s.engine.list_active_facts(None).await.unwrap()[0].id;
    let record = NewEvent {
        timestamp: Timestamp::now(),
        event_type: memory_engine::types::EventType::MemoryOp,
        payload: json!({}),
        source: "mcp".into(),
        session_id: None,
        scope_id: 1,
        origin_node_id: "mcp".into(),
        sequence_id: 0,
        created_at: None,
    };
    s.engine
        .forget_fact(id, &[HOME.to_owned()], "wrong", HOME, &record)
        .await
        .unwrap();

    let again = s.write(&upload(HOME), &items, &[]).await;
    assert_eq!(outcomes(&again), [ImportOutcome::Duplicate]);
    let other = vec![
        main_item("bf.9.s", 50, stop(StopOutcome::Completed, "forget me")),
        memory("bf.m.9", "forget me", at(60)),
    ];
    let other = s.write(&upload(HOME), &other, &[]).await;

    let blocked: Vec<&str> = other.facts.iter().map(|f| f.outcome).collect();
    assert_eq!(blocked, ["blocked", "blocked"]);
    assert_eq!(s.engine.list_active_facts(None).await.unwrap().len(), 0);
}

/// A record off the engine's invariants is refused with its reason and skipped: it holds no key,
/// and the rest of the upload is stored.
#[tokio::test]
async fn a_refused_record_is_skipped_and_counted() {
    let s = Store::new();
    let token = format!("me_{}", "Zq7Xw3Rt9Lp2Vb6Nm4Kc8Hd1Fs5Gj0Ay");
    let items = vec![
        main_item("bf.1.c", 0, compact("")),
        item("bf.2.p", 1, &token, Actor::Main, prompt("a token session")),
        main_item("bf.3.p", 2, prompt("kept")),
    ];

    let write = s.write(&upload(HOME), &items, &[]).await;

    assert_eq!(
        outcomes(&write),
        [
            ImportOutcome::Refused("the compaction summary is empty"),
            ImportOutcome::Refused("the session ID holds a machine token"),
            ImportOutcome::Stored,
        ]
    );
    assert_eq!(s.events().await.len(), 1);
    let fixed = vec![main_item("bf.1.c", 0, compact("now with a summary"))];
    let later = s.write(&upload(HOME), &fixed, &[]).await;
    assert_eq!(outcomes(&later), [ImportOutcome::Stored], "no key was held");
}

/// #584: a memory whose importance is off `[0, 1]` is refused, and the rest of the upload stored.
#[tokio::test]
async fn a_memory_whose_importance_is_out_of_range_is_refused() {
    let s = Store::new();
    let weighed = |id: &str, importance: f64| {
        let mut item = memory(id, id, at(0));
        if let ImportItem::Memory(memory) = &mut item {
            memory.item.importance = importance;
        }
        item
    };
    let items = [
        weighed("bf.m.1", 1.5),
        weighed("bf.m.2", f64::NAN),
        weighed("bf.m.3", 1.0),
    ];

    let write = s.write(&upload(HOME), &items, &[]).await;

    let refused = ImportOutcome::Refused("the memory's importance is outside [0, 1]");
    assert_eq!(outcomes(&write), [refused, refused, ImportOutcome::Stored]);
    assert_eq!(s.engine.list_active_facts(None).await.unwrap().len(), 1);
}

/// An imported memory names its machine in its metadata, and its event, which records the import,
/// is its `source_event_id`.
#[tokio::test]
async fn an_imported_memory_names_its_machine_and_event() {
    let s = Store::new();
    let mut upload = upload(HOME);
    upload.kind = "memory-file".into();
    upload.source = "memory/feedback_x.md".into();

    let write = s
        .write(&upload, &[memory("bf.m.1", "a rule", at(-5))], &[])
        .await;

    assert_eq!(write.facts[0].fact_type, FactType::Procedural);
    let fact = &s.engine.list_active_facts(None).await.unwrap()[0];
    assert_eq!(fact.metadata["machine"], "laptop");
    assert_eq!(fact.metadata["memory_type"], "feedback");
    let events = s.events().await;
    assert_eq!(fact.source_event_id, Some(events[0].id));
    assert_eq!(
        events[0].payload,
        json!({
            "machine": "laptop", "kind": "memory-file", "source": "memory/feedback_x.md",
            "harness": "claude-code", "client_version": "0.1.0", "project": provenance("/work/p"),
        })
    );
    assert_eq!(events[0].timestamp, at(-5));
}

/// A plugin store's rows are a copy (#1117): labelled with the store's kind and never live; a
/// prompt yields to the transcript import already holding its session's prompts, while its
/// stop and its memory, which no other import holds, are stored, the stop's fact dated by its
/// event and the memory's weight shown before the write.
#[tokio::test]
async fn a_copy_is_labelled_with_its_kind_and_yields() {
    let s = Store::new();
    s.write(
        &upload(HOME),
        &[main_item("bf.1.p", 0, prompt("Add a flag."))],
        &[],
    )
    .await;
    let copy = Upload {
        kind: "claude-memory".into(),
        source: "plugin-stores/claude-memory/claude-memory-none.jsonl".into(),
        copy: true,
        ..upload(HOME)
    };
    let observation = ImportItem::Memory(ImportMemory {
        event_id: "bf.claude-memory.o1".into(),
        body_sha256: digest("an observation"),
        body_size: 32,
        item: MemoryItem {
            text: "The flag is parsed once.".into(),
            fact_type: FactType::Episodic,
            importance: 0.6,
            time: at(5),
            metadata: json!({ "memory_type": "observation", "session_id": SESSION }),
        },
    });
    let items = vec![
        main_item("bf.claude-memory.a.p", 0, prompt("Add a flag.")),
        main_item(
            "bf.claude-memory.b.s",
            9,
            stop(StopOutcome::Completed, "Added the flag."),
        ),
        observation,
    ];

    let write = s.write(&copy, &items, &[]).await;

    let outcome = |id: &str| {
        write
            .items
            .iter()
            .find(|(_, item)| item.event_id == id)
            .map(|(outcome, _)| *outcome)
    };
    assert_eq!(
        outcome("bf.claude-memory.a.p"),
        Some(ImportOutcome::Superseded)
    );
    assert_eq!(outcome("bf.claude-memory.b.s"), Some(ImportOutcome::Stored));
    assert_eq!(outcome("bf.claude-memory.o1"), Some(ImportOutcome::Stored));
    assert_eq!(
        write
            .held_by
            .get(SESSION)
            .map(|h| h.iter().map(String::as_str).collect::<Vec<_>>()),
        Some(vec!["backfill"])
    );
    let fact = |id: &str| write.facts.iter().find(|f| f.event_id == id).unwrap();
    assert_eq!(fact("bf.claude-memory.b.s").fact_type, FactType::Episodic);
    assert_eq!(fact("bf.claude-memory.b.s").t_created, at(9));
    assert!((fact("bf.claude-memory.o1").importance - 0.6).abs() < f64::EPSILON);
    let copies: Vec<Event> = s
        .engine
        .replay_events(&ReplayFilter::default())
        .await
        .unwrap()
        .into_iter()
        .filter(|e| e.source == "claude-memory")
        .collect();
    assert_eq!(copies.len(), 2, "the stop and the memory's event");
    assert!(copies.iter().all(|e| e.origin_node_id == "backfill"));
}

/// One text filed under two projects is two memories, one in each.
#[tokio::test]
async fn identical_memory_bodies_in_two_projects_are_two_memories() {
    let s = Store::new();
    let other = "user:alice/project:q";
    s.write(&upload(HOME), &[memory("bf.m.1", "a rule", at(0))], &[])
        .await;
    s.write(&upload(other), &[memory("bf.m.2", "a rule", at(0))], &[])
        .await;

    let mut homes: Vec<i64> = s
        .engine
        .list_active_facts(None)
        .await
        .unwrap()
        .into_iter()
        .map(|f| f.scope_id)
        .collect();
    homes.sort_unstable();
    let mut want = vec![
        s.engine.resolve_scope_path(HOME).unwrap(),
        s.engine.resolve_scope_path(other).unwrap(),
    ];
    want.sort_unstable();
    assert_eq!(homes, want);
}

/// v4-shaped UUIDs from a fixed generator, never from a constant list a reader could tune.
fn uuids(n: usize) -> Vec<String> {
    let mut state: u64 = 0x9E37_79B9_7F4A_7C15;
    let mut next = move || {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        state
    };
    (0..n)
        .map(|_| {
            let (a, b) = (next(), next());
            let v4 = (b & 0x0FFF) | 0x4000;
            let variant = ((b >> 16) & 0x3FFF) | 0x8000;
            format!(
                "{:08x}-{:04x}-{v4:04x}-{variant:04x}-{:012x}",
                a >> 32,
                a & 0xFFFF,
                b >> 32 & 0xFFFF_FFFF_FFFF
            )
        })
        .collect()
}

/// Every event ID shape the readers mint survives the payload scrub, so the payload's
/// `event_id` is the receipt's.
#[tokio::test]
async fn import_ids_survive_the_payload_scrub() {
    for uuid in uuids(2000) {
        for id in [
            format!("bf.{uuid}.p"),
            format!("bf.{uuid}.s"),
            format!("bf.{uuid}.c"),
            format!("bf.{uuid}.t0"),
            format!("bf.{uuid}.t12"),
            uuid,
        ] {
            assert_eq!(memory_engine::redact::scrub(&id).unwrap(), id);
        }
    }
    let memory_id = format!("bf.m.{}", "0123456789abcdef01234567");
    assert_eq!(memory_engine::redact::scrub(&memory_id).unwrap(), memory_id);

    let s = Store::new();
    let uuid = &uuids(1)[0];
    let ids = [format!("bf.{uuid}.p"), format!("bf.{uuid}.t3")];
    let items = vec![
        main_item(&ids[0], 0, prompt("a prompt")),
        main_item(&ids[1], 1, tool(json!({}), "a result", &[])),
        memory(&memory_id, "a rule", at(2)),
    ];
    s.write(&upload(HOME), &items, &[]).await;
    let stored: Vec<String> = s
        .events()
        .await
        .iter()
        .filter_map(|e| e.payload["event_id"].as_str().map(str::to_owned))
        .collect();
    assert_eq!(stored, ids);
    let conn = rusqlite::Connection::open(&s.db).unwrap();
    let mut keys: Vec<String> = conn
        .prepare("SELECT event_id FROM lifecycle_receipts ORDER BY event_id")
        .unwrap()
        .query_map([], |r| r.get(0))
        .unwrap()
        .map(Result::unwrap)
        .collect();
    let mut want = vec![ids[0].clone(), ids[1].clone(), memory_id];
    want.sort();
    keys.sort();
    assert_eq!(keys, want);
}

/// A tool input's keys are content: a key holding the denylist literal or a known secret format
/// is redacted in the stored event and in its activity alike.
#[tokio::test]
async fn a_tool_input_key_is_redacted_in_the_event_and_the_activity() {
    let s = Store::new();
    let aws = format!("AKIA{}", "IOSFODNN7EXAMPLE");
    let input: serde_json::Map<String, Value> = [
        ("fixturehost".to_owned(), json!("a")),
        (aws.clone(), json!("b")),
    ]
    .into_iter()
    .collect();
    let items = vec![main_item(
        "bf.1.t0",
        0,
        tool(Value::Object(input), "ok", &[]),
    )];

    s.write(&upload(HOME), &items, &["fixturehost".to_owned()])
        .await;

    let stored = s.events().await[0].payload["input"].to_string();
    let conn = rusqlite::Connection::open(&s.db).unwrap();
    let args: String = conn
        .query_row("SELECT args FROM activities", [], |r| r.get(0))
        .unwrap();
    for text in [&stored, &args] {
        assert!(
            !text.contains("fixturehost") && !text.contains(&aws),
            "{text}"
        );
    }
    assert!(stored.contains("[REDACTED:aws-access-key]"), "{stored}");
}

/// A memory's metadata is the caller's beside the importer's own names: only those names, at
/// the top level, keep their key; any other key, nested ones included, is redacted like text.
#[tokio::test]
async fn a_memory_metadata_key_is_redacted_unless_it_is_the_importers() {
    let s = Store::new();
    let aws = format!("AKIA{}", "IOSFODNN7EXAMPLE");
    let mut metadata = serde_json::Map::new();
    metadata.insert("source".into(), json!("memory-dir"));
    metadata.insert("description".into(), json!("on fixturehost"));
    metadata.insert(aws.clone(), json!("a secret key"));
    metadata.insert("extra".into(), json!({ "fixturehost-note": "y" }));
    let items = vec![ImportItem::Memory(ImportMemory {
        event_id: "bf.m.1".into(),
        body_sha256: digest("a rule"),
        body_size: 6,
        item: MemoryItem {
            text: "a rule".into(),
            fact_type: FactType::Procedural,
            importance: 0.6,
            time: at(1),
            metadata: Value::Object(metadata),
        },
    })];

    s.write(&upload(HOME), &items, &["fixturehost".to_owned()])
        .await;

    let fact = &s.engine.list_active_facts(None).await.unwrap()[0];
    assert_eq!(
        fact.metadata,
        json!({
            "source": "memory-dir",
            "description": "on [REDACTED:denylist]",
            "[REDACTED:aws-access-key]": "a secret key",
            "extra": { "[REDACTED:denylist]-note": "y" },
            "machine": "laptop",
        })
    );
}

/// A key the core writes is the record's schema: the stub's `sensitive_path` and a memory's
/// metadata names are never rewritten, whatever the denylist holds, while their values lose it.
#[tokio::test]
async fn keys_the_core_writes_are_never_rewritten() {
    let s = Store::new();
    let denylist = ["path", "fixture", "memory_type"].map(str::to_owned);
    let path = format!("/work/fixture/{}", ".env");
    let items = vec![
        main_item(
            "bf.1.t0",
            0,
            tool(json!({ "file_path": path }), "X=1", &[path.as_str()]),
        ),
        ImportItem::Memory(ImportMemory {
            event_id: "bf.m.1".into(),
            body_sha256: digest("a rule"),
            body_size: 6,
            item: MemoryItem {
                text: "a rule".into(),
                fact_type: FactType::Procedural,
                importance: 0.6,
                time: at(1),
                metadata: json!({ "memory_type": "feedback", "description": "on fixture" }),
            },
        }),
    ];

    let write = s.write(&upload(HOME), &items, &denylist).await;

    let stub = format!("/work/[REDACTED:denylist]/{}", ".env");
    let events = s.events().await;
    let call = events
        .iter()
        .find(|e| e.payload["kind"] == "tool_use")
        .expect("the call");
    assert_eq!(call.payload["input"], json!({ "sensitive_path": stub }));
    let stubs: Vec<Option<&str>> = write
        .items
        .iter()
        .map(|(_, summary)| summary.stub.as_deref())
        .collect();
    assert_eq!(stubs, [None, Some(stub.as_str())], "the report's stub");
    let fact = &s.engine.list_active_facts(None).await.unwrap()[0];
    assert_eq!(fact.metadata["memory_type"], "feedback");
    assert_eq!(fact.metadata["description"], "on [REDACTED:denylist]");
}

/// A machine name is a validated identifier, stored as sent: one that reads as high-entropy (a
/// valid DNS label of 24 random characters) stays whole in the payload and in the memories'
/// metadata, so erasing the machine still takes every row its upload wrote.
#[tokio::test]
async fn a_high_entropy_machine_name_is_kept_and_erasable() {
    let s = Store::new();
    let machine = "q7m2x9k4v8w3z6p1r5t0y8u2";
    assert_ne!(
        memory_engine::redact::scrub(machine).unwrap(),
        machine,
        "as text, the name reads as a secret"
    );
    let mut upload = upload(HOME);
    upload.machine = machine.into();
    let items = vec![
        main_item("bf.1.s", 0, stop(StopOutcome::Completed, "a final message")),
        memory("bf.m.1", "a rule", at(1)),
    ];

    s.write(&upload, &items, &[]).await;

    let events = s.events().await;
    assert_eq!(events.len(), 2);
    for event in &events {
        assert_eq!(event.payload["machine"], machine, "{}", event.payload);
    }
    let facts = s.engine.list_active_facts(None).await.unwrap();
    assert_eq!(facts.len(), 2);
    for fact in &facts {
        assert_eq!(fact.metadata["machine"], machine);
    }
    let report = s
        .engine
        .erase(&memory_engine::types::EraseTarget::Machine(machine.into()))
        .await
        .unwrap();
    assert_eq!(report.erased_facts.len(), 2, "{report:?}");
    assert_eq!(s.events().await.len(), 0, "its events");
    let conn = rusqlite::Connection::open(&s.db).unwrap();
    let receipts: i64 = conn
        .query_row("SELECT COUNT(*) FROM lifecycle_receipts", [], |r| r.get(0))
        .unwrap();
    assert_eq!(receipts, 0, "its receipts");
}

/// The denylist holds host names, which are machine names: a literal equal to the machine and to
/// the session ID redacts content, never an identifier.
#[tokio::test]
async fn a_denylisted_machine_name_leaves_identifiers_intact() {
    let s = Store::new();
    let session = "fixture-session";
    let denylist = vec!["laptop".to_owned(), session.to_owned()];
    let items = vec![
        item(
            "bf.1.p",
            0,
            session,
            Actor::Main,
            prompt("ssh laptop for fixture-session"),
        ),
        item(
            "bf.2.s",
            1,
            session,
            Actor::Main,
            stop(StopOutcome::Completed, "done on laptop"),
        ),
    ];

    s.write(&upload(HOME), &items, &denylist).await;

    let events = s.events().await;
    assert_eq!(
        events[0].payload["prompt"],
        "ssh [REDACTED:denylist] for [REDACTED:denylist]"
    );
    for event in &events {
        assert_eq!(event.payload["machine"], "laptop");
        assert_eq!(event.session_id.as_deref(), Some(session));
    }
    assert_eq!(events[0].payload["event_id"], "bf.1.p");
    let fact = &s.engine.list_active_facts(None).await.unwrap()[0];
    assert_eq!(fact.content, "done on [REDACTED:denylist]");
    assert_eq!(fact.metadata["machine"], "laptop");
    assert_eq!(fact.metadata["session_id"], session);
}

/// The preview is a digest of every effect: the body, the denylist, a memory's date, a project
/// fact and a transcript's session ID each change it; the time of receipt alone does not.
#[tokio::test]
async fn the_preview_changes_with_every_effect_bearing_input() {
    let s = Store::new();
    let preview = |upload: Upload, items: Vec<ImportItem>, denylist: Vec<String>| {
        let engine = &s.engine;
        async move {
            engine
                .import_backfill(&upload, items, &denylist, BatchMode::DryRun)
                .await
                .unwrap()
                .preview
        }
    };
    let transcript = || an_upload();
    let base = preview(upload(HOME), transcript(), vec![]).await;

    let mut later = upload(HOME);
    later.received_at = received() + Duration::days(3);
    assert_eq!(
        preview(later, transcript(), vec![]).await,
        base,
        "receipt time"
    );
    // A body that differs only in what no item reads (a skipped entry) is another body.
    let mut edited = upload(HOME);
    edited.body_sha256 = digest("another body");
    assert_ne!(
        preview(edited, transcript(), vec![]).await,
        base,
        "the body's digest"
    );
    let mut recounted = upload(HOME);
    recounted.census = json!({ "skipped": { "progress": 2 } });
    assert_ne!(
        preview(recounted, transcript(), vec![]).await,
        base,
        "the census"
    );
    let mut refused = transcript();
    refused.push(main_item("bf.9.c", 30, compact("")));
    assert_ne!(
        preview(upload(HOME), refused, vec![]).await,
        base,
        "a refused item"
    );

    let mut body = transcript();
    body[0] = main_item("bf.1.p", 0, prompt("Add another flag."));
    assert_ne!(preview(upload(HOME), body, vec![]).await, base, "the body");
    assert_ne!(
        preview(upload(HOME), transcript(), vec!["unrelated".into()]).await,
        base,
        "the denylist"
    );
    let mut fact = upload(HOME);
    fact.provenance = provenance("/work/other");
    assert_ne!(
        preview(fact, transcript(), vec![]).await,
        base,
        "a project fact"
    );
    let resumed: Vec<ImportItem> = transcript()
        .into_iter()
        .map(|i| match i {
            ImportItem::Event(mut e) => {
                e.record.session_id = "another-session".into();
                ImportItem::Event(e)
            }
            other @ ImportItem::Memory(_) => other,
        })
        .collect();
    assert_ne!(
        preview(upload(HOME), resumed, vec![]).await,
        base,
        "the session ID alone"
    );

    let memory_upload = || Upload {
        kind: "memory-file".into(),
        ..upload(HOME)
    };
    let dated = preview(memory_upload(), vec![memory("bf.m.1", "r", at(0))], vec![]).await;
    assert_ne!(
        preview(memory_upload(), vec![memory("bf.m.1", "r", at(60))], vec![]).await,
        dated,
        "a memory's mtime"
    );
    let mut weighted = memory("bf.m.1", "r", at(0));
    if let ImportItem::Memory(m) = &mut weighted {
        m.item.importance = 0.9;
    }
    assert_ne!(
        preview(memory_upload(), vec![weighted], vec![]).await,
        dated,
        "a memory's importance, which the report shows"
    );
}

/// A source that hands over `items` and answers `census`.
fn source_of(
    items: Vec<ImportItem>,
    census: Value,
) -> impl FnOnce(&mut dyn FnMut(ImportItem)) -> Result<Value, &'static str> + Send + 'static {
    move |sink| {
        items.into_iter().for_each(sink);
        Ok(census)
    }
}

/// Items handed over one at a time import as the list of them does, sample included (#1189): the
/// census is the source's, the upload's own is not read, and a write has no sample.
#[tokio::test]
async fn a_source_imports_as_its_list_does() {
    let s = Store::new();
    let listed = upload(HOME);
    let streamed = Upload {
        census: json!("never read"),
        ..upload(HOME)
    };
    let source = || source_of(an_upload(), upload(HOME).census);
    let (want, want_sample) = s
        .engine
        .preview_backfill_with_event_sample(&listed, an_upload(), &[])
        .await
        .unwrap();

    let (dry, sample) = s
        .engine
        .import_backfill_from(&streamed, source(), &[], BatchMode::DryRun)
        .await
        .unwrap()
        .unwrap();

    assert_eq!(dry, want);
    assert_eq!(dry.census, upload(HOME).census);
    assert_eq!(sample, want_sample);
    assert_eq!(sample.len(), 2);

    let preview = dry.preview;
    let (write, sample) = s
        .engine
        .import_backfill_from(&streamed, source(), &[], BatchMode::Write { preview })
        .await
        .unwrap()
        .unwrap();
    assert!(write.committed);
    assert_eq!(write.items, want.items);
    assert_eq!(sample, []);
}

/// A source that fails after it handed items over answers its own error and applies nothing.
#[tokio::test]
async fn a_source_that_fails_late_applies_nothing() {
    let s = Store::new();
    let before = s.tables();
    let failing = |sink: &mut dyn FnMut(ImportItem)| {
        an_upload().into_iter().take(2).for_each(sink);
        Err("cut short")
    };

    let answer = s
        .engine
        .import_backfill_from(&upload(HOME), failing, &[], BatchMode::DryRun)
        .await
        .unwrap();

    assert_eq!(answer.unwrap_err(), "cut short");
    assert_eq!(s.tables(), before);
}

/// A source's error comes before the engine's own: an upload that cannot be read says so, as when
/// the reader ran before the import, whatever keeps the engine from importing it (#1189).
#[tokio::test]
async fn a_sources_error_comes_before_the_engines() {
    let s = Store::new();
    let read_only = MemoryEngine::builder(DIM)
        .path(&s.db)
        .read_only(true)
        .build()
        .unwrap();
    let failing = |_: &mut dyn FnMut(ImportItem)| Err("cut short");

    let answer = read_only
        .import_backfill_from(&upload(HOME), failing, &[], BatchMode::DryRun)
        .await
        .unwrap();
    assert_eq!(answer.unwrap_err(), "cut short");

    let source = source_of(an_upload(), Value::Null);
    let error = read_only
        .import_backfill_from(&upload(HOME), source, &[], BatchMode::DryRun)
        .await
        .unwrap_err();
    assert!(matches!(error, MemoryError::ReadOnly), "{error:?}");
}

/// The digest's bytes do not depend on how it is computed: the preview of a batch out of order,
/// with memories between its events, a refused and a skipped item, is what it was before the
/// effects were hashed one at a time (#1189).
#[tokio::test]
async fn the_preview_of_a_mixed_batch_is_pinned() {
    let s = Store::new();
    let items = vec![
        main_item("bf.4.c", 20, compact("The flag was added.")),
        memory("bf.m.2", "The second memory \u{e9}\n\"quoted\"", at(3)),
        main_item("bf.5.c", 1, compact("")),
        main_item("bf.1.p", 0, prompt("Add a flag on fixture-host.")),
        main_item(
            "bf.6.p",
            2,
            prompt("<task-notification>done</task-notification>"),
        ),
        item(
            "bf.2.t0",
            5,
            "s2",
            subagent(),
            tool(
                json!({ "command": "ls src", "limit": 1.5, "none": null }),
                "cli.rs\nlib.rs",
                &["ls", "src"],
            ),
        ),
        memory("bf.m.1", "The first memory", at(2)),
        main_item("bf.3.s", 9, stop(StopOutcome::Completed, "Added the flag.")),
    ];

    let dry = s
        .import(
            &upload(HOME),
            items,
            &["fixture-host".to_owned()],
            BatchMode::DryRun,
        )
        .await;

    let kinds =
        |want: fn(&ImportOutcome) -> bool| outcomes(&dry).iter().filter(|o| want(o)).count();
    assert_eq!(kinds(|o| matches!(o, ImportOutcome::Refused(_))), 1);
    assert_eq!(kinds(|o| matches!(o, ImportOutcome::Skipped(_))), 1);
    assert_eq!(kinds(|o| matches!(o, ImportOutcome::Stored)), 6);
    let preview = dry
        .preview
        .iter()
        .fold(String::new(), |hex, byte| format!("{hex}{byte:02x}"));
    assert_eq!(
        preview,
        "2daaa42b2adc670e75f11840149758863b3ae73682099dda8dedc9cf94834b66"
    );
}

/// #1356: a dry run gives the same preview, items and sample whether the engine holds the author's
/// list or the call brings it, and the list reaches all of them.
#[tokio::test]
async fn a_dry_run_is_the_same_whoever_gave_the_list() {
    let name = "orion-internal-codename";
    let list = [name.to_owned()];
    let items = vec![main_item(
        "bf.1.p",
        0,
        prompt(&format!("deploy {name} now")),
    )];
    let mut dry_runs = Vec::new();
    for (own, call) in [
        (Some(&list), &[] as &[String]),
        (None, &list),
        (Some(&list), &list),
        (None, &[]),
    ] {
        let mut builder = MemoryEngine::builder(DIM);
        if let Some(own) = own {
            builder = builder.denylist(own.to_vec());
        }
        let engine = builder.build().unwrap();
        let (dry, sample) = engine
            .preview_backfill_with_event_sample(&upload(HOME), items.clone(), call)
            .await
            .unwrap();
        dry_runs.push((dry.preview, format!("{:?}", dry.items), sample));
    }
    assert_eq!(dry_runs[0], dry_runs[1]);
    assert_eq!(dry_runs[0], dry_runs[2]);
    assert_ne!(dry_runs[0].0, dry_runs[3].0, "without a list");
    assert_eq!(
        dry_runs[0].2,
        [BackfillEventSample::Prompt {
            line: 1,
            text: "deploy [REDACTED:denylist] now".to_owned(),
        }]
    );
}

/// A dry run can sample the event texts it would store (#1170): a prompt and a tool call come
/// back as the write would hold them, after redaction, and the write's stored payload agrees.
#[tokio::test]
async fn sampled_backfill_dry_run_returns_the_stored_redacted_texts() {
    let s = Store::new();
    let aws = format!("AKIA{}", "IOSFODNN7EXAMPLE");
    let marker = "deploy the sampled marker";
    let items = vec![
        main_item("bf.1.p", 0, prompt(&format!("{marker} with {aws} now"))),
        main_item(
            "bf.2.t0",
            5,
            tool(json!({ "command": "cat .env" }), "X=1", &[]),
        ),
    ];
    let before = s.tables();

    let (dry, sample) = s
        .engine
        .preview_backfill_with_event_sample(&upload(HOME), items.clone(), &[])
        .await
        .unwrap();

    assert!(!dry.committed, "a dry run never commits");
    assert_eq!(s.tables(), before, "nothing written");
    assert_eq!(
        dry.items.iter().map(|(o, _)| *o).collect::<Vec<_>>(),
        [ImportOutcome::Stored, ImportOutcome::Stored]
    );
    assert_eq!(
        sample,
        [
            BackfillEventSample::Prompt {
                line: 1,
                text: format!("{marker} with [REDACTED:aws-access-key] now"),
            },
            BackfillEventSample::ToolUse {
                line: 1,
                input: Some(r#"{"command":"cat .env"}"#.to_owned()),
                result: Some("X=1".to_owned()),
            },
        ]
    );
    assert!(
        !format!("{sample:?}").contains(marker),
        "no content in Debug"
    );

    let write = s
        .import(
            &upload(HOME),
            items,
            &[],
            BatchMode::Write {
                preview: dry.preview,
            },
        )
        .await;
    assert!(write.committed);
    let events = s.events().await;
    let prompt = events
        .iter()
        .find(|e| e.payload["kind"] == "prompt")
        .expect("the prompt");
    let call = events
        .iter()
        .find(|e| e.payload["kind"] == "tool_use")
        .expect("the call");
    let BackfillEventSample::Prompt { text, .. } = &sample[0] else {
        panic!("a prompt sample");
    };
    let BackfillEventSample::ToolUse { input, result, .. } = &sample[1] else {
        panic!("a tool sample");
    };
    assert_eq!(
        memory_engine::redact::excerpt(prompt.payload["prompt"].as_str().unwrap()).unwrap(),
        *text,
        "the sample is the stored prompt at its line"
    );
    assert_eq!(call.payload["input"].to_string(), *input.as_ref().unwrap());
    assert_eq!(call.payload["result"].as_str(), result.as_deref());
}

/// The sample is deterministic for a given file, upload context and store: a later receipt
/// changes neither the sample nor the preview.
#[tokio::test]
async fn sampled_backfill_dry_run_is_deterministic_across_receipts() {
    let s = Store::new();
    let items = an_upload();
    let first = s
        .engine
        .preview_backfill_with_event_sample(&upload(HOME), items.clone(), &[])
        .await
        .unwrap();
    let later = Upload {
        received_at: received() + review(),
        ..upload(HOME)
    };
    let second = s
        .engine
        .preview_backfill_with_event_sample(&later, items, &[])
        .await
        .unwrap();

    assert_eq!(first.1, second.1, "the sample");
    assert_eq!(first.0.preview, second.0.preview, "the preview");
}

/// The IDs a ranking keeps from `prefix0..6`: the four lowest SHA-256 digests, sorted.
fn four_lowest(prefix: &str) -> Vec<String> {
    let mut ids: Vec<([u8; 32], String)> = (0..6)
        .map(|i| {
            let id = format!("{prefix}{i}");
            (Sha256::digest(id.as_bytes()).into(), id)
        })
        .collect();
    ids.sort();
    ids.truncate(4);
    let mut kept: Vec<String> = ids.into_iter().map(|(_, id)| id).collect();
    kept.sort();
    kept
}

/// The index a sample entry carries: `prompt 3` is 3, a tool's `{"command":"ls 3"}` is 13.
fn sampled_index(entry: &BackfillEventSample) -> u32 {
    match entry {
        BackfillEventSample::Prompt { text, .. } => text
            .trim_start_matches("prompt ")
            .parse()
            .expect("a prompt index"),
        BackfillEventSample::ToolUse { input, .. } => {
            input
                .as_ref()
                .expect("a command")
                .trim_start_matches(r#"{"command":"ls "#)
                .trim_end_matches(r#""}"#)
                .parse::<u32>()
                .expect("a tool index")
                + 10
        }
    }
}

/// The kept indices, by kind, from one sample.
fn sampled_indices(sample: &[BackfillEventSample], want: &str) -> Vec<String> {
    let mut kept: Vec<String> = sample
        .iter()
        .filter(|entry| {
            matches!(
                (want, entry),
                ("prompt", BackfillEventSample::Prompt { .. })
                    | ("tool", BackfillEventSample::ToolUse { .. })
            )
        })
        .map(|entry| match entry {
            BackfillEventSample::Prompt { text, .. } => {
                text.trim_start_matches("prompt ").to_owned()
            }
            BackfillEventSample::ToolUse { .. } => (sampled_index(entry) - 10).to_string(),
        })
        .collect();
    kept.sort();
    kept
}

/// Ranking is SHA-256 of the stable event ID with the order key as the tie-breaker: the four
/// lowest-ranked prompts and the four lowest-ranked tool calls.
#[tokio::test]
async fn sampled_backfill_dry_run_ranks_by_event_id_and_keeps_four_per_kind() {
    let s = Store::new();
    let mut items = Vec::new();
    for i in 0..6 {
        items.push(main_item(
            &format!("bf.p{i}"),
            i,
            prompt(&format!("prompt {i}")),
        ));
        items.push(main_item(
            &format!("bf.t{i}"),
            10 + i,
            tool(
                json!({ "command": format!("ls {i}") }),
                &format!("r{i}"),
                &[],
            ),
        ));
    }

    let (_, sample) = s
        .engine
        .preview_backfill_with_event_sample(&upload(HOME), items, &[])
        .await
        .unwrap();

    assert_eq!(sample.len(), 8);
    let want = |prefix: &str| -> Vec<String> {
        four_lowest(prefix)
            .iter()
            .map(|id| id.trim_start_matches(prefix).to_owned())
            .collect()
    };
    assert_eq!(sampled_indices(&sample, "prompt"), want("bf.p"));
    assert_eq!(sampled_indices(&sample, "tool"), want("bf.t"));
}

/// Entries come back in order-key order, and a kind with fewer eligible events keeps every one
/// of them: the ranking never lets a file's many tool calls crowd out its prompts.
#[tokio::test]
async fn sampled_backfill_dry_run_keeps_both_kinds_in_order_key_order() {
    let s = Store::new();
    let mut items: Vec<ImportItem> = (0..6)
        .map(|i| main_item(&format!("bf.m{i}"), i, prompt(&format!("prompt {i}"))))
        .collect();
    items.push(main_item(
        "bf.only",
        20,
        tool(json!({ "command": "ls 10" }), "only", &[]),
    ));

    let (_, sample) = s
        .engine
        .preview_backfill_with_event_sample(&upload(HOME), items, &[])
        .await
        .unwrap();

    let prompts = sampled_indices(&sample, "prompt").len();
    let tools = sampled_indices(&sample, "tool").len();
    assert_eq!((prompts, tools), (4, 1));
    let times: Vec<u32> = sample.iter().map(sampled_index).collect();
    let mut sorted = times.clone();
    sorted.sort_unstable();
    assert_eq!(times, sorted, "returned in order-key order");
}

/// A sample holds only what a reviewer can read: a stub, an empty prompt, a stop, a memory and
/// an already stored event contribute nothing, and duplicates never re-sample a committed upload.
#[tokio::test]
async fn sampled_backfill_dry_run_omits_what_cannot_be_reviewed() {
    let s = Store::new();
    let items = vec![
        main_item("bf.1.s", 0, stop(StopOutcome::Completed, "a message")),
        main_item("bf.2.p", 1, prompt("")),
        main_item(
            "bf.3.t0",
            2,
            tool(
                json!({ "file_path": "/work/p/.env" }),
                "X=1",
                &["/work/p/.env"],
            ),
        ),
        memory("bf.m.1", "a rule", at(3)),
    ];
    let (_, sample) = s
        .engine
        .preview_backfill_with_event_sample(&upload(HOME), items.clone(), &[])
        .await
        .unwrap();
    assert!(sample.is_empty(), "{sample:?}");

    let kept = vec![main_item("bf.4.p", 4, prompt("a prompt"))];
    s.write(&upload(HOME), &kept, &[]).await;
    let (_, sample) = s
        .engine
        .preview_backfill_with_event_sample(&upload(HOME), kept, &[])
        .await
        .unwrap();
    assert!(
        sample.is_empty(),
        "a duplicate is not a new write: {sample:?}"
    );

    // An empty prompt never takes one of the four slots, even when its digest ranks it first.
    let others: Vec<String> = (0..4).map(|i| format!("bf.ok{i}")).collect();
    let smallest = others
        .iter()
        .map(|id| Sha256::digest(id.as_bytes()))
        .min()
        .unwrap();
    let empty_id = (0..10_000u32)
        .map(|n| format!("bf.empty{n}"))
        .find(|id| Sha256::digest(id.as_bytes()) < smallest)
        .expect("an empty prompt ranking first");
    let mut items: Vec<ImportItem> = others
        .iter()
        .enumerate()
        .map(|(i, id)| {
            main_item(
                id,
                i64::try_from(i).unwrap(),
                prompt(&format!("prompt {i}")),
            )
        })
        .collect();
    items.push(main_item(&empty_id, 10, prompt("")));
    let (_, sample) = s
        .engine
        .preview_backfill_with_event_sample(&upload(HOME), items, &[])
        .await
        .unwrap();
    assert_eq!(sample.len(), 4, "the empty prompt is no slot: {sample:?}");
    assert!(sample.iter().all(|entry| matches!(
        entry,
        BackfillEventSample::Prompt { text, .. } if !text.is_empty()
    )));
}

/// A batch with a collision cannot commit, so its sample is empty: WYSIWYG over what the write
/// would do, never a sample of effects the store refuses.
#[tokio::test]
async fn sampled_backfill_dry_run_is_empty_when_an_item_collides() {
    let s = Store::new();
    s.write(
        &upload(HOME),
        &[main_item("bf.1.p", 0, prompt("the first body"))],
        &[],
    )
    .await;
    let items = vec![
        main_item("bf.1.p", 0, prompt("another body")),
        main_item("bf.2.p", 1, prompt("a fresh prompt")),
    ];

    let (dry, sample) = s
        .engine
        .preview_backfill_with_event_sample(&upload(HOME), items, &[])
        .await
        .unwrap();

    assert_eq!(
        dry.items.iter().map(|(o, _)| *o).collect::<Vec<_>>(),
        [ImportOutcome::Collision, ImportOutcome::Stored]
    );
    assert!(sample.is_empty(), "{sample:?}");
}

/// The fixed bounds: each excerpt is at most 512 bytes of valid UTF-8, a structured input is its
/// compact JSON, and an oversized stored prompt is capped at the settled cut the report's own
/// `excerpt` reproduces.
#[tokio::test]
async fn sampled_backfill_dry_run_caps_each_field() {
    let s = Store::new();
    let quoted = "\"".repeat(400);
    let compact = json!({ "command": "printf", "text": quoted.clone() }).to_string();
    assert!(
        compact.len() > 512,
        "the cap bites: {} bytes",
        compact.len()
    );
    let items = vec![
        main_item("bf.1.p", 0, prompt(&"€".repeat(400))),
        main_item(
            "bf.2.t0",
            1,
            tool(
                json!({ "command": "printf", "text": quoted }),
                &"é".repeat(600),
                &[],
            ),
        ),
    ];

    let (dry, sample) = s
        .engine
        .preview_backfill_with_event_sample(&upload(HOME), items.clone(), &[])
        .await
        .unwrap();

    let BackfillEventSample::Prompt { text, .. } = &sample[0] else {
        panic!("a prompt");
    };
    assert!(text.len() <= 512, "{} bytes", text.len());
    assert_eq!(
        text.chars().count(),
        510 / 3,
        "the cut walks a char boundary"
    );
    let BackfillEventSample::ToolUse { input, result, .. } = &sample[1] else {
        panic!("a tool");
    };
    let input = input.as_ref().unwrap();
    let result = result.as_ref().unwrap();
    assert!(input.len() <= 512, "{} bytes", input.len());
    assert!(result.len() <= 512);
    assert_eq!(result.chars().count(), 512 / 2, "a whole number of é");

    let write = s
        .import(
            &upload(HOME),
            items,
            &[],
            BatchMode::Write {
                preview: dry.preview,
            },
        )
        .await;
    assert!(write.committed);
    let events = s.events().await;
    for event in &events {
        if event.payload["kind"] == "prompt" {
            assert_eq!(
                memory_engine::redact::excerpt(event.payload["prompt"].as_str().unwrap()).unwrap(),
                *text
            );
        }
        if event.payload["kind"] == "tool_use" {
            assert_eq!(
                event.payload["input"].as_str(),
                Some(input.as_str()),
                "the stored cut of an escaped input"
            );
            assert_eq!(event.payload["result"].as_str().unwrap(), result);
        }
    }
}

/// The secret charset of a high-entropy token, for the cut test's fixture.
const ALPHABET: &[u8] = b"0123456789abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ";

/// A recognized secret is redacted before the sample is cut, whether it sits well before the
/// byte limit or straddles it: the collector never sees the key, and the cut never completes one.
#[tokio::test]
async fn sampled_backfill_dry_run_redacts_a_secret_at_the_cut() {
    let s = Store::new();
    let aws = format!("AKIA{}", "IOSFODNN7EXAMPLE");
    let before = format!("{} {aws} after", "x".repeat(400));
    let straddling = format!("{}{aws} after", "x".repeat(500));
    let items = vec![
        main_item("bf.1.p", 0, prompt(&before)),
        main_item("bf.2.p", 1, prompt(&straddling)),
    ];

    let (_, sample) = s
        .engine
        .preview_backfill_with_event_sample(&upload(HOME), items, &[])
        .await
        .unwrap();

    let BackfillEventSample::Prompt { text, .. } = &sample[0] else {
        panic!("a prompt sample");
    };
    assert!(text.contains("[REDACTED:aws-access-key]"), "{text}");
    assert!(!text.contains(&aws));
    let BackfillEventSample::Prompt { text, .. } = &sample[1] else {
        panic!("a prompt sample");
    };
    assert!(!text.contains(&aws), "the cut never completes the key");
    assert_eq!(text.len(), 512, "the cap still holds");
}

/// A cut can create a match the whole text did not hold: a 512-byte high-entropy prefix padded
/// with one repeated letter scores below the threshold whole and above it once cut, so the
/// sample is scrubbed again and never falls back to an unsettled prefix.
#[tokio::test]
async fn sampled_backfill_dry_run_scrubs_the_secret_its_cut_creates() {
    let s = Store::new();
    let mut state: u64 = 0x2545_F491_4F6C_DD1D;
    let mut next = move || {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        state
    };
    let mut token: String = (0..512)
        .map(|_| {
            let index = usize::try_from(next() % ALPHABET.len() as u64).unwrap();
            char::from(ALPHABET[index])
        })
        .collect();
    token.replace_range(..1, "7");
    let text = format!("{token}{}", "a".repeat(1000));
    assert_eq!(
        memory_engine::redact::scrub(&text).unwrap(),
        text,
        "the whole token scores below the entropy rule"
    );

    let items = vec![main_item("bf.1.p", 0, prompt(&text))];
    let (_, sample) = s
        .engine
        .preview_backfill_with_event_sample(&upload(HOME), items, &[])
        .await
        .unwrap();

    let BackfillEventSample::Prompt { text: sampled, .. } = &sample[0] else {
        panic!("a prompt sample");
    };
    assert!(
        sampled.contains("[REDACTED:high-entropy]"),
        "the cut's own match is scrubbed: {sampled:?}"
    );
    assert!(!sampled.contains(&token[..400]), "no unsettled prefix");
    assert!(sampled.len() <= 512);
}

/// Requesting the sample changes nothing of the import: the same dry run's report, preview and
/// items, so a write under that preview still lands.
#[tokio::test]
async fn sampled_backfill_dry_run_leaves_the_ordinary_report_unchanged() {
    let s = Store::new();
    let items = an_upload();
    let ordinary = s
        .import(&upload(HOME), items.clone(), &[], BatchMode::DryRun)
        .await;
    let (sampled, sample) = s
        .engine
        .preview_backfill_with_event_sample(&upload(HOME), items.clone(), &[])
        .await
        .unwrap();

    assert_eq!(sampled, ordinary);
    assert_ne!(sample.len(), 0);

    let write = s
        .import(
            &upload(HOME),
            items,
            &[],
            BatchMode::Write {
                preview: sampled.preview,
            },
        )
        .await;
    assert!(write.committed);
}
