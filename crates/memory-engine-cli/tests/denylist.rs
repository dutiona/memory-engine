//! The author denylist on the command line (#1356): a command that stores a text loads it before it
//! opens the store and refuses when it cannot be read; a command that stores none never reads it.

use std::path::{Path, PathBuf};

use assert_cmd::Command;
use memory_engine::MemoryEngine;
use predicates::prelude::*;
use serde_json::{Value, json};
use tempfile::TempDir;
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

const NAME: &str = "orion-internal-codename";
const SAID: &str = "redaction: built-in rules and 1 hidden names";

/// An embedded store with two facts, and a list that holds [`NAME`].
async fn store() -> (TempDir, PathBuf) {
    let dir = TempDir::new().unwrap();
    let db = dir.path().join("memory.db");
    std::fs::write(dir.path().join("denylist"), NAME).unwrap();
    let mut engine = MemoryEngine::builder(4).path(&db).build().unwrap();
    for content in ["the sky is blue", "the sky is azure"] {
        engine
            .add_fact_precomputed(
                &memory_engine::AddFactRequest {
                    content: content.into(),
                    fact_type: memory_engine::FactType::Semantic,
                    source_event_id: None,
                    scope: None,
                    opts: None,
                },
                vec![0.1, 0.2, 0.3, 0.4],
                &memory_engine::EmbeddingFingerprint::new("m", "test", 4),
                None,
            )
            .await
            .unwrap();
    }
    engine.close().await.unwrap();
    (dir, db)
}

fn cli(db: &Path, list: &Path) -> Command {
    let mut cmd = Command::cargo_bin("memory-engine-cli").unwrap();
    for (name, _) in std::env::vars_os() {
        if name.to_string_lossy().starts_with("MEMORY_ENGINE_") {
            cmd.env_remove(name);
        }
    }
    cmd.env("ME_REDACT_DENYLIST_FILE", list)
        .arg("--db")
        .arg(db)
        .args(["--format", "json"]);
    cmd
}

fn texts(db: &Path) -> Vec<String> {
    let conn = rusqlite::Connection::open(db).unwrap();
    let mut stmt = conn
        .prepare(
            "SELECT content || ' ' || metadata FROM facts UNION ALL SELECT payload FROM events",
        )
        .unwrap();
    let rows = stmt.query_map([], |r| r.get(0)).unwrap();
    rows.map(Result::unwrap).collect()
}

fn add_fact(content: &str, metadata: &str) -> Vec<String> {
    [
        "add-fact",
        "--content",
        content,
        "--fact-type",
        "semantic",
        "--embedding",
        "[0.1, 0.2, 0.3, 0.4]",
        "--embed-model",
        "m",
        "--embed-provider",
        "test",
        "--metadata",
        metadata,
    ]
    .map(str::to_owned)
    .to_vec()
}

const fn embed_args(url: &str) -> [&str; 6] {
    [
        "--embed-url",
        url,
        "--embed-model",
        "m",
        "--embed-provider",
        "test",
    ]
}

/// A mock embedder and model: the model's merge names what the list hides.
async fn models() -> MockServer {
    let server = MockServer::start().await;
    let merge =
        json!({ "merges": [{ "source_ids": [1, 2], "summary": format!("the sky of {NAME}") }] });
    Mock::given(method("POST"))
        .and(path("/api/generate"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "model": "m", "response": merge.to_string(), "done": true,
            "eval_count": 1, "prompt_eval_count": 1,
        })))
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/v1/embeddings"))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(json!({ "embedding": [0.1, 0.2, 0.3, 0.4] })),
        )
        .mount(&server)
        .await;
    server
}

#[tokio::test]
async fn add_fact_refuses_a_listed_name_in_its_text_and_replaces_one_in_its_metadata() {
    let (dir, db) = store().await;
    let list = dir.path().join("denylist");
    let before = texts(&db);
    cli(&db, &list)
        .args(add_fact(&format!("we use {NAME}"), "{}"))
        .assert()
        .failure()
        .stderr(predicate::str::contains(SAID))
        .stderr(predicate::str::contains(NAME).not());
    assert_eq!(texts(&db), before);

    let metadata = json!({ "host": NAME }).to_string();
    cli(&db, &list)
        .args(add_fact("we use ninja", &metadata))
        .assert()
        .success();
    let after = texts(&db);
    assert_eq!(after.len(), before.len() + 1);
    assert!(after.iter().any(|t| t.contains("[REDACTED:denylist]")));
    assert!(!after.iter().any(|t| t.contains(NAME)), "{after:?}");
}

#[tokio::test(flavor = "multi_thread")]
async fn batch_ingest_and_consolidate_store_and_embed_no_listed_name() {
    let (dir, db) = store().await;
    let list = dir.path().join("denylist");
    let server = models().await;
    let url = format!("{}/v1/embeddings", server.uri());
    let input = dir.path().join("facts.jsonl");
    std::fs::write(
        &input,
        json!({ "content": format!("we use {NAME}"), "fact_type": "semantic" }).to_string(),
    )
    .unwrap();
    cli(&db, &list)
        .args(["batch-ingest", "--file"])
        .arg(&input)
        .args(embed_args(&url))
        .assert()
        .success()
        .stderr(predicate::str::contains(SAID));
    let out = cli(&db, &list)
        .args(["consolidate", "--backend", "llm", "--llm-model", "m"])
        .args(["--llm-url", &format!("{}/api/generate", server.uri())])
        .args(embed_args(&url))
        .assert()
        .success();
    let report: Value = serde_json::from_slice(&out.get_output().stdout).unwrap();
    assert_eq!(report["applied"]["synthesized"], 1, "{report}");

    let after = texts(&db);
    for text in [
        "we use [REDACTED:denylist]",
        "the sky of [REDACTED:denylist]",
    ] {
        assert!(after.iter().any(|t| t.contains(text)), "{text}: {after:?}");
    }
    assert!(!after.iter().any(|t| t.contains(NAME)), "{after:?}");
    for request in server.received_requests().await.unwrap() {
        if request.url.path() == "/v1/embeddings" {
            let body = String::from_utf8_lossy(&request.body).into_owned();
            assert!(!body.contains(NAME), "the embedder saw it: {body}");
        }
    }
}

/// A list that cannot be read refuses each command that stores a text, with nothing opened,
/// migrated or created; it never stops one that stores none.
#[tokio::test]
async fn an_unreadable_list_refuses_the_commands_that_store_a_text_alone() {
    let (dir, db) = store().await;
    let absent = dir.path().join("absent");
    let input = dir.path().join("facts.jsonl");
    std::fs::write(
        &input,
        "{\"content\":\"a fact\",\"fact_type\":\"semantic\"}\n",
    )
    .unwrap();
    let input = input.to_str().unwrap();
    let url = "http://127.0.0.1:9/v1/embeddings";
    // An older store: a command that opens it would migrate it.
    let schema = |db: &Path| -> String {
        rusqlite::Connection::open(db)
            .unwrap()
            .query_row(
                "SELECT value FROM config WHERE key = 'schema_version'",
                [],
                |r| r.get(0),
            )
            .unwrap()
    };
    let older = memory_engine::CURRENT_SCHEMA_VERSION.saturating_sub(1);
    rusqlite::Connection::open(&db)
        .unwrap()
        .execute(
            "UPDATE config SET value = ?1 WHERE key = 'schema_version'",
            [older.to_string()],
        )
        .unwrap();
    let before = (texts(&db), schema(&db));
    let mut batch = vec!["batch-ingest", "--file", input];
    batch.extend(embed_args(url));
    let mut llm = vec!["consolidate", "--backend", "llm", "--llm-model", "m"];
    llm.extend(["--llm-url", url]);
    llm.extend(embed_args(url));
    let relane = [
        "relane",
        "--machine",
        "laptop",
        "--event-id",
        "p1",
        "--lane",
        "beta",
        "--reason",
        "r",
        "--actor",
        "o",
    ];
    let fact = add_fact("a fact", "{}");
    let logs = dir.path().to_str().unwrap();
    let mut bootstrap = vec!["bootstrap", "--jsonl-dir", logs];
    bootstrap.extend(embed_args(url));
    let refused: Vec<Vec<&str>> = vec![
        fact.iter().map(String::as_str).collect(),
        batch.clone(),
        bootstrap,
        vec!["consolidate"],
        llm,
        relane.to_vec(),
        vec!["index-prompts"],
    ];
    for args in refused {
        cli(&db, &absent)
            .args(&args)
            .assert()
            .failure()
            .stderr(predicate::str::contains(
                "failed to load the author denylist",
            ));
        assert_eq!((texts(&db), schema(&db)), before, "{args:?}");
    }
    let new = dir.path().join("new.db");
    batch.extend(["--create", "--embed-dim", "4"]);
    cli(&new, &absent)
        .args(&batch)
        .assert()
        .failure()
        .stderr(predicate::str::contains(
            "failed to load the author denylist",
        ));
    assert!(!new.exists());

    for args in [
        vec!["migrate"],
        vec!["record-outcome", "--fact-id", "1", "--outcome", "positive"],
        vec!["erase", "--fact", "2"],
        vec!["prune", "--min-importance", "0"],
    ] {
        cli(&db, &absent).args(&args).assert().success();
    }
    // It opened the store and answered about the memory: the list did not stop it.
    cli(&db, &absent)
        .args(["unforget", "1"])
        .assert()
        .failure()
        .stderr(predicate::str::contains("fact 1 is not forgotten"));
}
