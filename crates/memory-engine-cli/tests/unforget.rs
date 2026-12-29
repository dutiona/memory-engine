//! `unforget`: the maintenance command that reverses a forget (#1023, ADR-0020 §8).

use std::path::{Path, PathBuf};

use assert_cmd::Command;
use memory_engine::StoreLock;
use memory_engine::types::{AddFactRequest, EventType, FactType, NewEvent};
use predicates::prelude::*;
use tempfile::TempDir;

fn record() -> NewEvent {
    NewEvent {
        timestamp: memory_engine::types::Timestamp::now(),
        event_type: EventType::MemoryOp,
        payload: serde_json::json!({ "tool": "forget" }),
        source: "test".into(),
        session_id: None,
        scope_id: 1,
        origin_node_id: "test".into(),
        sequence_id: 0,
        created_at: None,
    }
}

/// A store with a laptop-bucket fact (id 1) forgotten with the reason `it moved`, and a live
/// one (id 2); `expired` forgets an already expired fact instead of a live one, and `copy`
/// adds an identical copy of fact 1 (id 3), which the forget takes too.
async fn store(expired: bool, copy: bool) -> (TempDir, PathBuf) {
    let dir = TempDir::new().unwrap();
    let db = dir.path().join("memory.db");
    let mut engine = memory_engine::MemoryEngine::builder(4)
        .path(db.clone())
        .build()
        .unwrap();
    let fingerprint = memory_engine::EmbeddingFingerprint::new("mock", "test", 4);
    let contents: &[&str] = if copy {
        &["the kestrel nests", "the falcon hunts", "the kestrel nests"]
    } else {
        &["the kestrel nests", "the falcon hunts"]
    };
    for content in contents {
        engine
            .add_fact_precomputed(
                &AddFactRequest {
                    content: (*content).into(),
                    fact_type: FactType::Semantic,
                    source_event_id: None,
                    scope: Some("unscoped:laptop".into()),
                    opts: None,
                },
                vec![0.1, 0.2, 0.3, 0.4],
                &fingerprint,
                None,
            )
            .await
            .unwrap();
    }
    engine.close().await.unwrap();
    if expired {
        rusqlite::Connection::open(&db)
            .unwrap()
            .execute_batch("UPDATE facts SET t_expired = '2026-01-01T00:00:00+00:00' WHERE id = 1")
            .unwrap();
    }
    let mut engine = memory_engine::MemoryEngine::builder(4)
        .path(db.clone())
        .build()
        .unwrap();
    engine
        .forget_fact(
            1,
            &["unscoped:laptop".into()],
            "it moved",
            "unscoped:laptop",
            &record(),
        )
        .await
        .unwrap();
    engine.close().await.unwrap();
    (dir, db)
}

fn cli(db: &Path) -> Command {
    let mut cmd = Command::cargo_bin("memory-engine-cli").unwrap();
    cmd.env_remove("ME_REDACT_DENYLIST_FILE");
    cmd.arg("--db").arg(db);
    cmd
}

fn kestrel_found(db: &Path) -> bool {
    let out = cli(db)
        .args(["--format", "json", "query", "kestrel"])
        .assert()
        .success()
        .get_output()
        .stdout
        .clone();
    String::from_utf8(out)
        .unwrap()
        .contains("the kestrel nests")
}

#[tokio::test]
async fn unforget_returns_a_forgotten_fact_to_recall() {
    let (_dir, db) = store(false, false).await;
    assert!(!kestrel_found(&db));
    cli(&db)
        .args(["unforget", "1"])
        .assert()
        .success()
        .stdout("unforgot fact 1: back in recall\n");
    assert!(kestrel_found(&db));
}

#[tokio::test]
async fn unforget_says_when_the_fact_stays_out_of_recall() {
    let (_dir, db) = store(true, false).await;
    cli(&db)
        .args(["--format", "json", "unforget", "1"])
        .assert()
        .success()
        .stdout(predicate::str::contains(r#""active": false"#));
    assert!(!kestrel_found(&db));
}

#[tokio::test]
async fn unforget_lists_every_copy_it_restores() {
    let (_dir, db) = store(false, true).await;
    cli(&db)
        .args(["--format", "plain", "unforget", "1"])
        .assert()
        .success()
        .stdout("fact_id=1 active=true\nfact_id=3 active=true\n");
}

#[tokio::test]
async fn unforget_refuses_while_the_store_is_held() {
    let (_dir, db) = store(false, false).await;
    {
        let _held = StoreLock::acquire(&db).unwrap();
        cli(&db)
            .args(["unforget", "1"])
            .assert()
            .failure()
            .code(1)
            .stderr(predicate::str::contains("memory.db.store-lock"))
            .stderr(predicate::str::contains(
                "stop the memory-engine server first",
            ));
        assert!(!kestrel_found(&db), "still forgotten");
    }
    cli(&db).args(["unforget", "1"]).assert().success();
}

#[tokio::test]
async fn unforget_of_a_fact_that_is_not_forgotten_or_missing_fails() {
    let (_dir, db) = store(false, false).await;
    cli(&db)
        .args(["unforget", "2"])
        .assert()
        .failure()
        .code(1)
        .stderr(predicate::str::contains("fact 2 is not forgotten"));
    cli(&db)
        .args(["unforget", "99"])
        .assert()
        .failure()
        .code(1)
        .stderr(predicate::str::contains("fact 99 not found"));
}

#[tokio::test]
async fn explain_names_a_forgotten_fact_and_why() {
    let (_dir, db) = store(false, false).await;
    cli(&db)
        .args(["explain", "1"])
        .assert()
        .success()
        .stdout(predicate::str::contains("Forgotten"))
        .stdout(predicate::str::contains("it moved"));
}

/// What a store records of its embedding: (`embedding_spaces` rows, `config.embed_dim`).
fn recorded(db: &Path) -> (i64, Option<String>) {
    let conn =
        rusqlite::Connection::open_with_flags(db, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)
            .unwrap();
    let spaces = conn
        .query_row("SELECT COUNT(*) FROM embedding_spaces", [], |r| r.get(0))
        .unwrap();
    let dim = conn
        .query_row(
            "SELECT value FROM config WHERE key = 'embed_dim'",
            [],
            |r| r.get(0),
        )
        .ok();
    (spaces, dim)
}

// #1097: a fresh store whose facts all wait for their first vector has no identity. Every
// maintenance command opens it, and the writing ones record no identity.
#[tokio::test]
async fn a_store_whose_facts_all_wait_serves_every_maintenance_command() {
    let dir = TempDir::new().unwrap();
    let db = dir.path().join("waiting.db");
    let mut engine = memory_engine::MemoryEngine::builder(4)
        .path(db.clone())
        .build()
        .unwrap();
    for content in ["the kestrel nests", "the falcon hunts", "the owl waits"] {
        engine
            .add_fact_deferred(&AddFactRequest {
                content: content.into(),
                fact_type: FactType::Semantic,
                source_event_id: None,
                scope: Some("unscoped:laptop".into()),
                opts: None,
            })
            .await
            .unwrap();
    }
    engine
        .forget_fact(
            1,
            &["unscoped:laptop".into()],
            "it moved",
            "unscoped:laptop",
            &record(),
        )
        .await
        .unwrap();
    engine.close().await.unwrap();
    assert_eq!(recorded(&db), (0, Some("4".into())));

    cli(&db)
        .args(["--format", "plain", "stats"])
        .assert()
        .success()
        .stdout(predicate::str::contains("facts.active=2"));
    let snapshot = dir.path().join("snapshot.json");
    cli(&db)
        .args(["export", "-o"])
        .arg(&snapshot)
        .assert()
        .success();
    assert!(
        std::fs::read_to_string(&snapshot)
            .unwrap()
            .contains("the owl waits")
    );
    cli(&db).args(["unforget", "1"]).assert().success();
    assert_eq!(
        recorded(&db),
        (0, Some("4".into())),
        "unforget stamps nothing"
    );
    cli(&db)
        .args(["--format", "plain", "stats"])
        .assert()
        .success()
        .stdout(predicate::str::contains("facts.active=3"));
    cli(&db)
        .args(["erase", "--fact", "2"])
        .assert()
        .success()
        .stdout(predicate::str::contains("facts=1"));
    assert_eq!(recorded(&db), (0, Some("4".into())), "erase stamps nothing");
}

// --- a prompt's forget (#1339, #1351): by its negative ID ---

const PROJECT: &str = "user:alice/project:p";

/// Deliver a prompt of an ended session of the project, as its hook would; its ID in `recall`.
async fn typed(engine: &memory_engine::MemoryEngine, id: &str, session: &str, text: &str) -> i64 {
    use memory_engine::types::lifecycle::{Actor, Content, Delivery, NeutralRecord};
    let now = memory_engine::types::Timestamp::now();
    let delivery = Delivery {
        machine: "laptop".into(),
        event_id: id.into(),
        time: now,
        seq: 1,
        harness: "claude-code".into(),
        client_version: "1.0.0".into(),
        body_sha256: [0; 32],
        body_size: 42,
        received_at: now,
        home: PROJECT.into(),
        provenance: serde_json::json!({ "facts": {}, "dropped": {}, "key": null, "rules": 1 }),
    };
    let record = NeutralRecord {
        session_id: session.into(),
        actor: Actor::Main,
        cwd: None,
        harness_version: None,
        content: Content::Prompt {
            text: Some(text.into()),
        },
    };
    engine
        .record_lifecycle_event(&delivery, Ok(record), &[])
        .await
        .unwrap();
    // Its session is over: a prompt of an open session is never shown on its own machine.
    let later = now + memory_engine::types::Duration::seconds(7_200);
    engine.end_idle_segments(later).await.unwrap();
    let found = shown(engine, "kestrel").await;
    -found
        .iter()
        .find(|hit| hit.content == text)
        .map(|hit| hit.event_id)
        .unwrap_or_else(|| panic!("the prompt is searchable: {found:?}"))
}

/// The prompts a search of the project shows for `word`.
async fn shown(
    engine: &memory_engine::MemoryEngine,
    word: &str,
) -> Vec<memory_engine::types::PromptHit> {
    engine
        .search_prompts(
            &[PROJECT.to_owned()],
            Some(word.to_owned()),
            None,
            "laptop",
            5,
        )
        .await
        .unwrap()
}

fn open(db: &Path) -> memory_engine::MemoryEngine {
    memory_engine::MemoryEngine::builder(4)
        .path(db.to_path_buf())
        .build()
        .unwrap()
}

#[tokio::test]
async fn unforget_returns_a_forgotten_prompt_to_recall() {
    let dir = TempDir::new().unwrap();
    let db = dir.path().join("memory.db");
    let mut engine = open(&db);
    let text = "why does the kestrel nest in the tower";
    let first = typed(&engine, "e1", "s1", text).await;
    let again = typed(&engine, "e2", "s2", text).await;
    assert!(first < 0 && again < 0);
    let forgotten = engine
        .forget_fact(
            again,
            &[PROJECT.into()],
            "typed by mistake",
            PROJECT,
            &record(),
        )
        .await
        .unwrap()
        .0;
    assert_eq!(forgotten, memory_engine::types::ForgetOutcome::Forgotten);
    // The forget hides every prompt of its text.
    assert_eq!(shown(&engine, "kestrel").await, []);
    engine.close().await.unwrap();

    // The prompt that no forget names, and a number that names no prompt.
    let other = if first == again { first - 1 } else { first };
    cli(&db)
        .args(["unforget", &other.to_string()])
        .assert()
        .failure()
        .stderr(predicate::str::contains(format!(
            "prompt {other} is not forgotten"
        )));
    cli(&db)
        .args(["unforget", "-9999"])
        .assert()
        .failure()
        .stderr(predicate::str::contains("prompt -9999 not found"));

    cli(&db)
        .args(["unforget", &again.to_string()])
        .assert()
        .success()
        .stdout(format!("unforgot prompt {again}: back in recall\n"));
    let mut engine = open(&db);
    assert_eq!(shown(&engine, "kestrel").await.len(), 1);
    engine.close().await.unwrap();
}

/// A forgotten memory hides the prompts of exactly its text, those typed meanwhile included,
/// and `unforget` on the memory shows them again. A prompt's own forget, with the memory's
/// still there, is said to be still out of recall when it is reversed.
#[tokio::test]
async fn a_forgotten_memory_hides_the_prompts_of_its_text_until_it_is_unforgotten() {
    let dir = TempDir::new().unwrap();
    let db = dir.path().join("memory.db");
    let mut engine = open(&db);
    let text = "the kestrel nests in the north tower";
    let fingerprint = memory_engine::EmbeddingFingerprint::new("mock", "test", 4);
    let memory = engine
        .add_fact_precomputed(
            &AddFactRequest {
                content: text.into(),
                fact_type: FactType::Semantic,
                source_event_id: None,
                scope: Some(PROJECT.into()),
                opts: None,
            },
            vec![0.1, 0.2, 0.3, 0.4],
            &fingerprint,
            None,
        )
        .await
        .unwrap();
    let before = typed(&engine, "e1", "s1", text).await;
    engine
        .forget_fact(memory, &[PROJECT.into()], "it moved", PROJECT, &record())
        .await
        .unwrap();
    assert_eq!(shown(&engine, "kestrel").await, []);
    // Typed while the memory is forgotten: kept, and hidden with the other.
    use memory_engine::types::lifecycle::{Actor, Content, Delivery, NeutralRecord};
    let now = memory_engine::types::Timestamp::now();
    let delivery = Delivery {
        machine: "laptop".into(),
        event_id: "e2".into(),
        time: now,
        seq: 1,
        harness: "claude-code".into(),
        client_version: "1.0.0".into(),
        body_sha256: [0; 32],
        body_size: 42,
        received_at: now,
        home: PROJECT.into(),
        provenance: serde_json::json!({ "facts": {}, "dropped": {}, "key": null, "rules": 1 }),
    };
    let record_meanwhile = NeutralRecord {
        session_id: "s2".into(),
        actor: Actor::Main,
        cwd: None,
        harness_version: None,
        content: Content::Prompt {
            text: Some(text.into()),
        },
    };
    engine
        .record_lifecycle_event(&delivery, Ok(record_meanwhile), &[])
        .await
        .unwrap();
    let later = now + memory_engine::types::Duration::seconds(7_200);
    engine.end_idle_segments(later).await.unwrap();
    assert_eq!(shown(&engine, "kestrel").await, []);
    // The text is blocked already: a prompt's forget adds nothing.
    let again = engine
        .forget_fact(before, &[PROJECT.into()], "again", PROJECT, &record())
        .await
        .unwrap()
        .0;
    assert_eq!(again, memory_engine::types::ForgetOutcome::AlreadyForgotten);
    engine.close().await.unwrap();

    cli(&db)
        .args(["unforget", &before.to_string()])
        .assert()
        .failure()
        .stderr(predicate::str::contains("is not forgotten"));
    cli(&db)
        .args(["unforget", &memory.to_string()])
        .assert()
        .success();
    let mut engine = open(&db);
    let back = shown(&engine, "kestrel").await;
    assert_eq!(back.len(), 1, "one text, once: {back:?}");
    assert_ne!(-back[0].event_id, before, "at its newest date");
    engine.close().await.unwrap();
}
