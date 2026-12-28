//! `erase`: the one maintenance command that deletes (#1023, ADR-0020 §8).

use std::path::{Path, PathBuf};

use assert_cmd::Command;
use memory_engine::StoreLock;
use memory_engine::types::{AddFactOptions, AddFactRequest, EventType, FactType, NewEvent};
use predicates::prelude::*;
use tempfile::TempDir;

/// A sentinel the porter stemmer keeps whole, so a raw byte search finds every copy.
const SENTINEL: &str = "zqxjvkpwqq";

fn event(payload: serde_json::Value) -> NewEvent {
    NewEvent {
        timestamp: memory_engine::types::Timestamp::now(),
        event_type: EventType::MemoryOp,
        payload,
        source: "mcp".into(),
        session_id: None,
        scope_id: 1,
        origin_node_id: "mcp".into(),
        sequence_id: 0,
        created_at: None,
    }
}

/// A store with laptop's remembered fact 1 (its record is event 1), desktop's fact 2 and
/// laptop's sentinel fact 3, which was recalled and forgotten with a reason quoting it, so
/// earlier versions of its row exist in the file and its tombstone holds the sentinel.
async fn store() -> (TempDir, PathBuf) {
    let dir = TempDir::new().unwrap();
    let db = dir.path().join("memory.db");
    let mut engine = memory_engine::MemoryEngine::builder(4)
        .path(db.clone())
        .build()
        .unwrap();
    let fingerprint = memory_engine::EmbeddingFingerprint::new("mock", "test", 4);
    let laptop_record = engine
        .ingest_at(
            "unscoped:laptop",
            &event(serde_json::json!({ "tool": "remember", "machine": "laptop" })),
        )
        .await
        .unwrap();
    for (content, home, machine, source) in [
        (
            "the kestrel nests",
            "unscoped:laptop",
            "laptop",
            Some(laptop_record),
        ),
        ("the falcon hunts", "unscoped:desktop", "desktop", None),
        (SENTINEL, "unscoped:laptop", "laptop", None),
    ] {
        engine
            .add_fact_precomputed(
                &AddFactRequest {
                    content: content.into(),
                    fact_type: FactType::Semantic,
                    source_event_id: source,
                    scope: Some(home.into()),
                    opts: Some(AddFactOptions {
                        metadata: Some(serde_json::json!({ "machine": machine })),
                        ..Default::default()
                    }),
                },
                vec![0.1, 0.2, 0.3, 0.4],
                &fingerprint,
                None,
            )
            .await
            .unwrap();
    }
    engine
        .execute_query(&memory_engine::MemoryQuery::new().text(format!("\"{SENTINEL}\"")))
        .await
        .unwrap();
    engine
        .forget_fact(
            3,
            &["unscoped:laptop".into()],
            &format!("{SENTINEL} was wrong"),
            "unscoped:laptop",
            &event(serde_json::json!({ "tool": "forget", "machine": "laptop" })),
        )
        .await
        .unwrap();
    engine.close().await.unwrap();
    (dir, db)
}

fn cli(db: &Path) -> Command {
    let mut cmd = Command::cargo_bin("memory-engine-cli").unwrap();
    cmd.arg("--db").arg(db);
    cmd
}

fn sql_i64(db: &Path, sql: &str) -> i64 {
    rusqlite::Connection::open(db)
        .unwrap()
        .query_row(sql, [], |r| r.get(0))
        .unwrap()
}

fn json_report(db: &Path, args: &[&str]) -> serde_json::Value {
    let out = cli(db)
        .args(["--format", "json", "erase"])
        .args(args)
        .assert()
        .success()
        .get_output()
        .stdout
        .clone();
    serde_json::from_slice(&out).unwrap()
}

fn holds_sentinel(dir: &Path) -> Vec<String> {
    std::fs::read_dir(dir)
        .unwrap()
        .map(|e| e.unwrap().path())
        .filter(|p| p.is_file())
        .filter(|p| {
            std::fs::read(p)
                .unwrap()
                .windows(SENTINEL.len())
                .any(|w| w == SENTINEL.as_bytes())
        })
        .map(|p| p.display().to_string())
        .collect()
}

#[tokio::test]
async fn erase_of_a_forgotten_fact_leaves_no_byte_of_its_content() {
    let (dir, db) = store().await;
    assert!(
        !holds_sentinel(dir.path()).is_empty(),
        "the fixture holds it"
    );
    let report = json_report(&db, &["--fact", "3"]);
    assert_eq!(report["erased_facts"], serde_json::json!([3]));
    assert_eq!(report["purged"], true, "{report}");
    assert_eq!(holds_sentinel(dir.path()), Vec::<String>::new());
}

/// An embedder that echoes its input in a rejection (#1021) leaves it in the queue's
/// last error and pause error, outside the fact's rows.
#[tokio::test]
async fn erase_of_a_waiting_fact_leaves_no_byte_of_an_error_that_echoed_it() {
    let dir = TempDir::new().unwrap();
    let db = dir.path().join("memory.db");
    let mut engine = memory_engine::MemoryEngine::builder(4)
        .path(db.clone())
        .build()
        .unwrap();
    let id = engine
        .add_fact_deferred(&AddFactRequest {
            content: SENTINEL.into(),
            fact_type: FactType::Semantic,
            source_event_id: None,
            scope: None,
            opts: None,
        })
        .await
        .unwrap();
    let memory_engine::NextEmbedding::Due(item) = engine.next_embedding().await.unwrap() else {
        panic!("the fact waits for its vector");
    };
    let echo = memory_engine::EmbedderError::KeyRejected(format!("401: bad key for {SENTINEL}"));
    engine
        .settle_embedding(
            &item,
            Err(echo.into()),
            &memory_engine::EmbeddingFingerprint::new("mock", "test", 4),
            memory_engine::Backoff::DEFAULT,
        )
        .await
        .unwrap();
    engine.close().await.unwrap();
    assert!(
        !holds_sentinel(dir.path()).is_empty(),
        "the fixture holds it"
    );

    json_report(&db, &["--fact", &id.to_string()]);
    assert_eq!(holds_sentinel(dir.path()), Vec::<String>::new());
    let status = cli(&db)
        .args(["--format", "json", "status"])
        .assert()
        .success()
        .get_output()
        .stdout
        .clone();
    let status: serde_json::Value = serde_json::from_slice(&status).unwrap();
    assert!(status["paused_since"].is_string(), "{status}");
    assert!(status["pause_error"].is_null(), "{status}");
    assert!(status["last_error"].is_null(), "{status}");
}

/// The drain takes an item, the fact is erased while its embed call runs, and then the
/// embedder's rejection echoing it is settled (#1021): nothing of it comes back.
#[tokio::test]
async fn a_settle_after_the_erase_writes_no_byte_of_the_fact() {
    let dir = TempDir::new().unwrap();
    let db = dir.path().join("memory.db");
    let mut engine = memory_engine::MemoryEngine::builder(4)
        .path(db.clone())
        .build()
        .unwrap();
    let id = engine
        .add_fact_deferred(&AddFactRequest {
            content: SENTINEL.into(),
            fact_type: FactType::Semantic,
            source_event_id: None,
            scope: None,
            opts: None,
        })
        .await
        .unwrap();
    let memory_engine::NextEmbedding::Due(item) = engine.next_embedding().await.unwrap() else {
        panic!("the fact waits for its vector");
    };
    let report = engine
        .erase(&memory_engine::types::EraseTarget::Fact(id))
        .await
        .unwrap();
    assert_eq!(report.erased_facts, [id]);

    let echo = memory_engine::EmbedderError::InputRejected(format!("400: cannot embed {SENTINEL}"));
    engine
        .settle_embedding(
            &item,
            Err(echo.into()),
            &memory_engine::EmbeddingFingerprint::new("mock", "test", 4),
            memory_engine::Backoff::DEFAULT,
        )
        .await
        .unwrap();
    engine.close().await.unwrap();
    assert_eq!(holds_sentinel(dir.path()), Vec::<String>::new());
}

#[tokio::test]
async fn erase_fact_keeps_a_remember_record_linkable() {
    let (_dir, db) = store().await;
    json_report(&db, &["--fact", "1"]);
    assert_eq!(sql_i64(&db, "SELECT COUNT(*) FROM events WHERE id = 1"), 1);
    let linked: String = rusqlite::Connection::open(&db)
        .unwrap()
        .query_row(
            "SELECT json_extract(payload, '$.linked') FROM events
             WHERE source = 'maintenance' ORDER BY id DESC LIMIT 1",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(linked, r#"[{"fact":1,"source_event":1}]"#);
}

/// Several facts go in one run, one report and one purge (#1204): fact 3 holds the sentinel in
/// its earlier row versions and its tombstone, and no byte of it is left.
#[tokio::test]
async fn erase_takes_several_facts_in_one_run() {
    let (dir, db) = store().await;
    let report = json_report(&db, &["--fact", "3", "--fact", "1", "--fact", "3"]);
    assert_eq!(
        report["erased_facts"],
        serde_json::json!([1, 3]),
        "{report}"
    );
    assert_eq!(report["deleted"]["facts"], 2, "{report}");
    assert_eq!(report["purged"], true, "{report}");
    assert_eq!(sql_i64(&db, "SELECT COUNT(*) FROM facts"), 1);
    assert_eq!(
        sql_i64(
            &db,
            "SELECT COUNT(*) FROM events WHERE source = 'maintenance'"
        ),
        1,
        "one record for the run"
    );
    assert_eq!(holds_sentinel(dir.path()), Vec::<String>::new());
}

/// An unknown id among known ones: the known go and the store is purged, so the retry
/// the command prints after a failed purge (the same arguments) still means something; the
/// unknown ones fail the run (exit 1) and are named.
#[tokio::test]
async fn erase_of_known_and_unknown_facts_takes_the_known_and_names_the_unknown() {
    let (_dir, db) = store().await;
    let out = cli(&db)
        .args([
            "--format", "json", "erase", "--fact", "98", "--fact", "1", "--fact", "99",
        ])
        .assert()
        .failure()
        .code(1)
        .stderr(predicate::str::contains("facts 98, 99 not found; purged"))
        .get_output()
        .stdout
        .clone();
    let report: serde_json::Value = serde_json::from_slice(&out).unwrap();
    assert_eq!(report["erased_facts"], serde_json::json!([1]), "{report}");
    assert_eq!(report["purged"], true, "{report}");
    assert_eq!(sql_i64(&db, "SELECT COUNT(*) FROM facts WHERE id = 1"), 0);
    assert_eq!(sql_i64(&db, "SELECT COUNT(*) FROM facts"), 2);
}

/// A dry run lists what would go and keeps everything: the store file is byte for byte as it
/// was and so is its snapshot sidecar.
#[tokio::test]
async fn erase_dry_run_writes_nothing() {
    let (dir, db) = store().await;
    let before = std::fs::read(&db).unwrap();
    let sidecar = db.with_extension("db.snapshot");
    let sidecar_before = std::fs::read(&sidecar).unwrap();
    let report = json_report(&db, &["--dry-run", "--fact", "3", "--fact", "1"]);
    assert_eq!(
        report["erased_facts"],
        serde_json::json!([1, 3]),
        "{report}"
    );
    assert_eq!(report["deleted"]["facts"], 2, "{report}");
    assert_eq!(report["purged"], false, "{report}");
    assert_eq!(sql_i64(&db, "SELECT COUNT(*) FROM facts"), 3);
    assert_eq!(
        sql_i64(
            &db,
            "SELECT COUNT(*) FROM events WHERE source = 'maintenance'"
        ),
        0
    );
    assert!(
        std::fs::read(&db).unwrap() == before,
        "the store file changed"
    );
    assert!(
        std::fs::read(&sidecar).unwrap() == sidecar_before,
        "the sidecar changed"
    );
    assert!(!holds_sentinel(dir.path()).is_empty(), "nothing was purged");
}

/// A dry run on a store from an older schema is refused rather than migrating it first.
#[tokio::test]
async fn erase_dry_run_refuses_a_store_that_needs_migrating() {
    let (_dir, db) = store().await;
    rusqlite::Connection::open(&db)
        .unwrap()
        .execute(
            "UPDATE config SET value = '1' WHERE key = 'schema_version'",
            [],
        )
        .unwrap();
    let before = std::fs::read(&db).unwrap();
    cli(&db)
        .args(["erase", "--dry-run", "--fact", "1"])
        .assert()
        .failure()
        .code(1)
        .stderr(predicate::str::contains("run migrate first"));
    assert!(
        std::fs::read(&db).unwrap() == before,
        "the store file changed"
    );
}

#[tokio::test]
async fn erase_dry_run_prints_what_would_go_and_names_the_unknown() {
    let (_dir, db) = store().await;
    cli(&db)
        .args(["erase", "--dry-run", "--fact", "1", "--fact", "2"])
        .assert()
        .success()
        .stdout(
            "would erase: activities=0 checkpoints=0 edges=0 events=0 facts=2 injections=0 \
             prompts=0 quarantined=0 receipts=0 segments=0 summaries=0 uptake=0\n\
             would erase facts: [1, 2]\n",
        );
    cli(&db)
        .args(["erase", "--dry-run", "--fact", "1", "--fact", "99"])
        .assert()
        .failure()
        .code(1)
        .stderr(predicate::str::contains(
            "fact 99 not found; dry run, nothing written",
        ));
    cli(&db)
        .args(["erase", "--dry-run", "--machine", "laptop"])
        .assert()
        .success()
        .stdout(predicate::str::starts_with("would erase: "));
    assert_eq!(sql_i64(&db, "SELECT COUNT(*) FROM facts"), 3);
}

/// The plain report names the facts and the copies left for `--fact`, and stays as it was for
/// `--machine`.
#[tokio::test]
async fn erase_plain_lists_the_facts_it_took() {
    let (_dir, db) = store().await;
    let plain = |args: &[&str]| {
        String::from_utf8(
            cli(&db)
                .args(["--format", "plain", "erase"])
                .args(args)
                .assert()
                .success()
                .get_output()
                .stdout
                .clone(),
        )
        .unwrap()
    };
    let out = plain(&["--fact", "1", "--fact", "2"]);
    assert!(out.ends_with("erased_facts=1,2\ncopies=\n"), "{out}");
    let out = plain(&["--dry-run", "--machine", "laptop"]);
    assert!(out.starts_with("dry_run=true\n"), "{out}");
    let out = plain(&["--machine", "laptop"]);
    assert!(
        !out.contains("erased_facts") && !out.contains("dry_run"),
        "{out}"
    );
}

/// `--machine`'s report keeps its shape: no facts line, the same counts line.
#[tokio::test]
async fn erase_machine_prints_the_counts_line_alone() {
    let (_dir, db) = store().await;
    cli(&db)
        .args(["erase", "--machine", "laptop"])
        .assert()
        .success()
        .stdout(
            "erased: activities=0 checkpoints=0 edges=0 events=2 facts=2 injections=0 \
             prompts=0 quarantined=0 receipts=0 segments=0 summaries=0 uptake=0\n",
        );
}

#[tokio::test]
async fn erase_machine_keeps_every_other_machine() {
    let (_dir, db) = store().await;
    let report = json_report(&db, &["--machine", "laptop"]);
    assert_eq!(report["erased_facts"], serde_json::json!([1, 3]));
    assert_eq!(report["deleted"]["events"], 2, "{report}");
    assert_eq!(sql_i64(&db, "SELECT COUNT(*) FROM facts WHERE id = 2"), 1);
    let again = json_report(&db, &["--machine", "laptop"]);
    assert!(
        again["deleted"]
            .as_object()
            .unwrap()
            .values()
            .all(|n| n == 0),
        "{again}"
    );
}

/// The store's embedding identity, for the importer.
struct Fixed;
impl memory_engine::EmbeddingProvider for Fixed {
    fn embed(&self, _: &str) -> memory_engine::Result<Vec<f32>> {
        Ok(vec![0.1, 0.2, 0.3, 0.4])
    }
    fn fingerprint(&self) -> memory_engine::EmbeddingFingerprint {
        memory_engine::EmbeddingFingerprint::new("mock", "test", 4)
    }
}

#[tokio::test]
async fn erase_keeps_a_forgotten_facts_tombstone() {
    let (dir, db) = store().await;
    json_report(&db, &["--fact", "3"]);
    assert_eq!(
        sql_i64(
            &db,
            "SELECT COUNT(*) FROM fact_tombstones WHERE fact_id IS NULL"
        ),
        1
    );
    let memories = dir.path().join("md");
    std::fs::create_dir(&memories).unwrap();
    std::fs::write(memories.join("s.md"), format!("{SENTINEL}\n")).unwrap();
    let engine = memory_engine::MemoryEngine::builder(4)
        .path(db.clone())
        .build()
        .unwrap();
    let report = engine
        .bootstrap_memory_directory(
            &memories,
            std::sync::Arc::new(Fixed),
            &memory_engine::BootstrapConfig::default(),
            None,
        )
        .await
        .unwrap();
    assert_eq!(report.facts_blocked, 1, "the block survives the erasure");
}

#[tokio::test]
async fn erase_refuses_an_invalid_machine_name() {
    let (_dir, db) = store().await;
    cli(&db)
        .args(["erase", "--machine", "a/b"])
        .assert()
        .failure()
        .code(1)
        .stderr(predicate::str::contains("DNS label"));
}

#[tokio::test]
async fn erase_fact_of_a_missing_fact_exits_1_and_purges() {
    let (_dir, db) = store().await;
    cli(&db)
        .args(["erase", "--fact", "99"])
        .assert()
        .failure()
        .code(1)
        .stderr(predicate::str::contains("fact 99 not found; purged"));
}

/// [`store`], whose fact 2 came from a backfill upload: its event and that event's receipt.
async fn store_with_an_import() -> (TempDir, PathBuf) {
    let (dir, db) = store().await;
    rusqlite::Connection::open(&db)
        .unwrap()
        .execute_batch(
            "INSERT INTO events (id, timestamp, event_type, payload, source)
                 VALUES (100, '2026-01-01T00:00:00+00:00', 'system_event', '{}', 'backfill');
             INSERT INTO lifecycle_receipts (machine, event_id, body_sha256, received_at, event_row)
                 VALUES ('desktop', 'bf.m.1', zeroblob(32), '2026-01-01T00:00:00+00:00', 100);
             UPDATE facts SET source_event_id = 100 WHERE id = 2;",
        )
        .unwrap();
    (dir, db)
}

const RECEIPTS: &str = "SELECT COUNT(*) FROM lifecycle_receipts";

/// `--with-receipt` also takes an imported memory's event and receipt (#1188); without it both
/// stay.
#[tokio::test]
async fn erase_with_receipt_takes_the_event_and_the_receipt() {
    let (_dir, db) = store_with_an_import().await;
    let dry = json_report(&db, &["--dry-run", "--fact", "2", "--with-receipt"]);
    assert_eq!(dry["deleted"]["receipts"], 1, "{dry}");
    assert_eq!(sql_i64(&db, RECEIPTS), 1);
    cli(&db)
        .args(["erase", "--fact", "2", "--with-receipt"])
        .assert()
        .success()
        .stdout(
            "erased: activities=0 checkpoints=0 edges=0 events=1 facts=1 injections=0 \
             prompts=0 quarantined=0 receipts=1 segments=0 summaries=0 uptake=0\n\
             erased facts: [2]\n",
        );
    assert_eq!(sql_i64(&db, RECEIPTS), 0);
    // The retry of a failed purge: the target is gone, the purge runs.
    cli(&db)
        .args(["erase", "--fact", "2", "--with-receipt"])
        .assert()
        .failure()
        .code(1)
        .stderr(predicate::str::contains("fact 2 not found; purged"));

    let (_dir, db) = store_with_an_import().await;
    let report = json_report(&db, &["--fact", "2"]);
    assert_eq!(report["deleted"]["events"], 0, "{report}");
    assert_eq!(sql_i64(&db, RECEIPTS), 1);
}

#[tokio::test]
async fn with_receipt_refuses_a_remembered_fact() {
    let (_dir, db) = store_with_an_import().await;
    cli(&db)
        .args(["erase", "--fact", "2", "--fact", "1", "--with-receipt"])
        .assert()
        .failure()
        .code(1)
        .stdout("")
        .stderr(predicate::str::contains("nothing erased: facts [1]"));
    assert_eq!(sql_i64(&db, "SELECT COUNT(*) FROM facts"), 3);
    assert_eq!(sql_i64(&db, RECEIPTS), 1);
}

#[tokio::test]
async fn with_receipt_needs_a_fact() {
    let (_dir, db) = store().await;
    cli(&db)
        .args(["erase", "--machine", "laptop", "--with-receipt"])
        .assert()
        .failure()
        .code(2);
    assert_eq!(sql_i64(&db, "SELECT COUNT(*) FROM facts"), 3);
}

#[tokio::test]
async fn erase_prints_its_copies_and_orphans() {
    let (_dir, db) = store().await;
    // Fact 1 superseded fact 2, and fact 4 is a copy of fact 1.
    rusqlite::Connection::open(&db)
        .unwrap()
        .execute_batch(
            "UPDATE facts SET t_expired = '2026-01-01T00:00:00+00:00' WHERE id = 2;
             INSERT INTO edges (source_fact_id, target_fact_id, relation_type, t_created)
                 VALUES (1, 2, 'supersedes', '2026-01-01T00:00:00+00:00');
             INSERT INTO facts (content, content_hash, embedding, fact_type, t_created,
                                last_accessed, scope_id)
                 SELECT content, content_hash, embedding, fact_type, t_created, last_accessed,
                        scope_id
                 FROM facts WHERE id = 1;",
        )
        .unwrap();
    cli(&db)
        .args(["erase", "--fact", "1"])
        .assert()
        .success()
        .stdout(
            "erased: activities=0 checkpoints=0 edges=1 events=0 facts=1 injections=0 \
             prompts=0 quarantined=0 receipts=0 segments=0 summaries=0 uptake=0\n\
             erased facts: [1]\n\
             copies left: [4]\n\
             orphaned (still expired): [2]\n",
        );
}

#[tokio::test]
async fn erase_needs_exactly_one_target() {
    let (_dir, db) = store().await;
    cli(&db).arg("erase").assert().failure().code(2);
    cli(&db)
        .args(["erase", "--fact", "1", "--machine", "laptop"])
        .assert()
        .failure()
        .code(2);
    cli(&db)
        .args(["erase", "--dry-run"])
        .assert()
        .failure()
        .code(2);
}

#[tokio::test]
async fn erase_refuses_while_the_store_is_held() {
    let (_dir, db) = store().await;
    {
        let _held = StoreLock::acquire(&db).unwrap();
        cli(&db)
            .args(["erase", "--machine", "laptop"])
            .assert()
            .failure()
            .code(1)
            .stderr(predicate::str::contains(
                "stop the memory-engine server first",
            ));
        assert_eq!(sql_i64(&db, "SELECT COUNT(*) FROM facts"), 3);
    }
    cli(&db)
        .args(["erase", "--machine", "laptop"])
        .assert()
        .success();
}

/// A store where `laptop` typed one prompt; its event's row.
async fn store_with_a_prompt() -> (TempDir, PathBuf, i64) {
    let dir = TempDir::new().unwrap();
    let db = dir.path().join("memory.db");
    assert_eq!(
        deliver_the_prompt(&db).await,
        memory_engine::types::lifecycle::Recorded::Stored { fact: None }
    );
    let event = sql_i64(&db, "SELECT event_id FROM prompts");
    (dir, db, event)
}

/// Deliver laptop's one prompt to the store at `db`, as its hook would, and close the store.
async fn deliver_the_prompt(db: &Path) -> memory_engine::types::lifecycle::Recorded {
    use memory_engine::types::lifecycle::{Actor, Content, Delivery, NeutralRecord};
    let mut engine = memory_engine::MemoryEngine::builder(4)
        .path(db.to_path_buf())
        .build()
        .unwrap();
    let now = memory_engine::types::Timestamp::now();
    let delivery = Delivery {
        machine: "laptop".into(),
        event_id: "e1".into(),
        time: now,
        seq: 1,
        harness: "claude-code".into(),
        client_version: "1.0.0".into(),
        body_sha256: [0; 32],
        body_size: 42,
        received_at: now,
        home: "user:alice/project:demo".into(),
        provenance: serde_json::json!({ "facts": {}, "dropped": {}, "key": null, "rules": 1 }),
    };
    let record = NeutralRecord {
        session_id: "s".into(),
        actor: Actor::Main,
        cwd: None,
        harness_version: None,
        content: Content::Prompt {
            text: Some(format!("why does the {SENTINEL} wade in the shallows")),
        },
    };
    let recorded = engine
        .record_lifecycle_event(&delivery, Ok(record), &[])
        .await
        .unwrap();
    engine.close().await.unwrap();
    recorded
}

/// #1339, decision 9: `erase --prompt` takes the prompt out of recall for good and says what it
/// does not do: the event keeps the text, and only `--machine` removes it from the log.
#[tokio::test]
async fn erase_prompt_takes_the_prompt_and_leaves_its_event() {
    let (_dir, db, event) = store_with_a_prompt().await;
    let id = format!("-{event}");
    cli(&db)
        .args(["status"])
        .assert()
        .success()
        .stdout(predicate::str::contains(
            "prompts: 1 kept; 1 waiting for a vector; 0 failed",
        ));

    let dry = json_report(&db, &["--prompt", &id, "--dry-run"]);
    assert_eq!(dry["deleted"], serde_json::json!({ "prompts": 1 }));
    assert_eq!(sql_i64(&db, "SELECT COUNT(*) FROM prompts"), 1);

    cli(&db)
        .args(["erase", "--prompt", &id])
        .assert()
        .success()
        .stdout(
            "erased: prompts=1\nthe prompt's text stays in its event: only `erase --machine` removes \
             it from the log\n",
        );
    assert_eq!(sql_i64(&db, "SELECT COUNT(*) FROM prompts"), 0);
    assert_eq!(
        sql_i64(
            &db,
            "SELECT COUNT(*) FROM prompts_fts WHERE prompts_fts MATCH 'shallows'"
        ),
        0
    );
    // Its text is blocked by a tombstone that names nothing, and its event still holds it.
    assert_eq!(
        sql_i64(
            &db,
            "SELECT COUNT(*) FROM fact_tombstones
              WHERE fact_id IS NULL AND prompt_event_id IS NULL AND record_event_id IS NULL"
        ),
        1
    );
    assert_eq!(
        sql_i64(
            &db,
            &format!(
                "SELECT COUNT(*) FROM events WHERE id = {event} AND payload LIKE '%{SENTINEL}%'"
            )
        ),
        1
    );

    // `dump events` still shows the text, and a repeated delivery is a duplicate: no row again.
    cli(&db)
        .args(["--format", "json", "dump", "events"])
        .assert()
        .success()
        .stdout(predicate::str::contains(SENTINEL));
    assert_eq!(
        deliver_the_prompt(&db).await,
        memory_engine::types::lifecycle::Recorded::Duplicate
    );
    assert_eq!(sql_i64(&db, "SELECT COUNT(*) FROM prompts"), 0);

    // Erased twice, or never kept: not found. A positive number is no prompt's ID.
    cli(&db)
        .args(["erase", "--prompt", &id])
        .assert()
        .failure()
        .stderr(predicate::str::contains(format!("prompt {id} not found")));
    cli(&db).args(["erase", "--prompt", "7"]).assert().failure();

    // The machine's erasure takes the event, and with it the text.
    cli(&db)
        .args(["erase", "--machine", "laptop"])
        .assert()
        .success();
    assert_eq!(
        sql_i64(
            &db,
            &format!("SELECT COUNT(*) FROM events WHERE payload LIKE '%{SENTINEL}%'")
        ),
        0
    );
}

#[tokio::test]
async fn erase_machine_takes_its_prompts() {
    let (_dir, db, _event) = store_with_a_prompt().await;
    let report = json_report(&db, &["--machine", "laptop"]);
    assert_eq!(report["deleted"]["prompts"], 1);
    assert_eq!(sql_i64(&db, "SELECT COUNT(*) FROM prompts"), 0);
    assert_eq!(
        sql_i64(
            &db,
            "SELECT COUNT(*) FROM prompts_fts WHERE prompts_fts MATCH 'shallows'"
        ),
        0
    );
}
