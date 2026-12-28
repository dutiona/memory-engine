//! Integration tests for the `consolidate` subcommand (#554), both backends.
//!
//! The LLM backend test drives a real CLI subprocess against a wiremock Ollama
//! `/api/generate` endpoint plus a wiremock embedding endpoint — the end-to-end seam
//! the efficiency×quality benchmark uses. The subprocess makes blocking HTTP calls, so
//! it runs inside `spawn_blocking` while the test's runtime serves wiremock.

use std::path::{Path, PathBuf};

use assert_cmd::Command;
use serde_json::Value;
use tempfile::TempDir;
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

const DIM: usize = 4;

struct FakeEmbed;
impl memory_engine::EmbeddingProvider for FakeEmbed {
    fn embed(&self, _text: &str) -> memory_engine::Result<Vec<f32>> {
        Ok(vec![0.1, 0.2, 0.3, 0.4])
    }
    fn fingerprint(&self) -> memory_engine::EmbeddingFingerprint {
        memory_engine::EmbeddingFingerprint::new("mock", "test", DIM)
    }
}

/// Create a DB with three undreamt facts (ids 1, 2, 3) at embedding dim 4.
async fn create_db() -> (TempDir, PathBuf) {
    let dir = TempDir::new().unwrap();
    let db_path = dir.path().join("test.db");
    let engine = memory_engine::MemoryEngine::builder(DIM)
        .path(db_path.clone())
        .build()
        .unwrap();
    let embedder: std::sync::Arc<dyn memory_engine::EmbeddingProvider> =
        std::sync::Arc::new(FakeEmbed);
    for content in ["the sky is blue", "the sky is azure", "rust is fast"] {
        engine
            .add_fact(
                &memory_engine::AddFactRequest {
                    content: content.into(),
                    fact_type: memory_engine::FactType::Semantic,
                    source_event_id: None,
                    scope: None,
                    opts: None,
                },
                embedder.clone(),
                None,
            )
            .await
            .unwrap();
    }
    drop(engine);
    (dir, db_path)
}

/// Run `consolidate` and return the parsed JSON result.
fn run_consolidate(db: &Path, extra: &[&str]) -> Value {
    let mut args = vec![
        "--db",
        db.to_str().unwrap(),
        "--format",
        "json",
        "consolidate",
    ];
    args.extend_from_slice(extra);
    let out = Command::cargo_bin("memory-engine-cli")
        .unwrap()
        .env_remove("ME_REDACT_DENYLIST_FILE")
        .args(&args)
        .output()
        .unwrap();
    assert!(out.status.success(), "consolidate failed: {out:?}");
    serde_json::from_slice(&out.stdout).expect("valid JSON on stdout")
}

#[tokio::test]
async fn dream_cycle_backend_drains_and_runs_in_one_invocation() {
    let (_dir, db) = create_db().await;

    // The #209 guard defers the first guarded call (fresh caller writes), but the CLI
    // drains the deferral internally, so a single `consolidate` invocation runs+applies.
    let res = run_consolidate(&db, &["--backend", "dream-cycle"]);
    assert_eq!(res["backend"], "dream-cycle");
    assert_eq!(
        res["outcome"], "ran",
        "drain loop runs in one invocation: {res}"
    );
    assert!(res["applied"].is_object(), "applied result present");
    assert!(
        res["llm"].is_null(),
        "dream-cycle backend reports no LLM stats"
    );
}

/// The memory service's store holds many Homes, and this command reads and writes across all of
/// them (#1277): refused before anything is opened for writing, whichever mark the service left.
#[tokio::test]
async fn a_store_the_service_has_written_is_refused_untouched() {
    let marks = [
        "INSERT INTO events (timestamp, event_type, source) VALUES ('t', 'memory_op', 'mcp')",
        "INSERT INTO lifecycle_receipts (machine, event_id, body_sha256, received_at, quarantine)
         VALUES ('laptop', 'e1', zeroblob(32), 't', '{}')",
    ];
    for mark in marks {
        let (_dir, db) = create_db().await;
        let conn = rusqlite::Connection::open(&db).unwrap();
        conn.execute_batch(mark).unwrap();
        // One file, so that comparing its bytes compares the store.
        conn.execute_batch("PRAGMA journal_mode = DELETE").unwrap();
        drop(conn);
        let before = std::fs::read(&db).unwrap();
        for backend in ["dream-cycle", "llm"] {
            let out = Command::cargo_bin("memory-engine-cli")
                .unwrap()
                .env_remove("ME_REDACT_DENYLIST_FILE")
                .args(["--db", db.to_str().unwrap(), "consolidate"])
                .args(["--backend", backend])
                .args(["--llm-url", "http://127.0.0.1:9/", "--llm-model", "m"])
                .args(["--embed-url", "http://127.0.0.1:9/", "--embed-model", "m"])
                .output()
                .unwrap();
            let stderr = String::from_utf8_lossy(&out.stderr);
            assert!(!out.status.success(), "{backend}: {mark}");
            assert!(stderr.contains("the memory service"), "{stderr}");
        }
        assert_eq!(std::fs::read(&db).unwrap(), before, "{mark}");
    }
}

/// One memory file imported as `machine` with a client of `client_version`, under a denylist that
/// holds the bootstrap's own name.
async fn import_as(db: &Path, machine: &str, client_version: String) {
    use memory_engine::bootstrap::read_memory_file;
    use memory_engine::types::Timestamp;
    use memory_engine::types::lifecycle::{BatchMode, Upload};

    let engine = memory_engine::MemoryEngine::builder(DIM)
        .path(db.to_path_buf())
        .build()
        .unwrap();
    let now = Timestamp::now();
    let items = read_memory_file("note.md", "project:demo", b"Tabs, not spaces.\n", now)
        .unwrap()
        .items;
    let upload = Upload {
        machine: machine.into(),
        harness: "claude-code".into(),
        client_version,
        kind: "memory-file".into(),
        source: "note.md".into(),
        received_at: now,
        home: "project:demo".into(),
        provenance: serde_json::json!({ "facts": {}, "dropped": {}, "key": null, "rules": 1 }),
        body_sha256: [7; 32],
        census: Value::Null,
        copy: false,
    };
    let denylist = ["bootstrap".to_owned()];
    let dry = engine
        .import_backfill(&upload, items.clone(), &denylist, BatchMode::DryRun)
        .await
        .unwrap();
    let write = BatchMode::Write {
        preview: dry.preview,
    };
    let written = engine
        .import_backfill(&upload, items, &denylist, write)
        .await
        .unwrap();
    assert!(written.committed);
}

/// The bootstrap writes through the capture path, receipts included, and its store is still an
/// embedded one (#1172).
#[tokio::test]
async fn a_bootstrapped_store_still_consolidates() {
    use memory_engine::bootstrap::{CLIENT, MACHINE};
    let (_dir, db) = create_db().await;
    import_as(&db, MACHINE, format!("{CLIENT}0.2.0")).await;
    let res = run_consolidate(&db, &["--backend", "dream-cycle"]);
    assert_eq!(res["outcome"], "ran", "{res}");
}

/// The mark is what the client says of itself, never the machine's name, which a server may know.
#[tokio::test]
async fn an_upload_of_a_machine_named_bootstrap_is_the_services() {
    let (_dir, db) = create_db().await;
    import_as(&db, memory_engine::bootstrap::MACHINE, "0.2.0".into()).await;
    let out = Command::cargo_bin("memory-engine-cli")
        .unwrap()
        .env_remove("ME_REDACT_DENYLIST_FILE")
        .args(["--db", db.to_str().unwrap(), "consolidate"])
        .args(["--backend", "dream-cycle"])
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        !out.status.success() && stderr.contains("the memory service"),
        "{stderr}"
    );
}

/// An embedded store may name its scopes as the service names Homes: labels are not the test.
#[tokio::test]
async fn an_embedded_store_with_user_scopes_still_runs() {
    let (_dir, db) = create_db().await;
    let engine = memory_engine::MemoryEngine::builder(DIM)
        .path(db.clone())
        .build()
        .unwrap();
    for path in ["user:michael/project:demo", "unscoped:laptop"] {
        engine.ensure_scope_path(path).await.unwrap();
    }
    drop(engine);
    let res = run_consolidate(&db, &["--backend", "dream-cycle"]);
    assert_eq!(res["outcome"], "ran", "{res}");
}

#[tokio::test]
async fn llm_backend_requires_its_urls() {
    let (_dir, db) = create_db().await;
    let out = Command::cargo_bin("memory-engine-cli")
        .unwrap()
        .env_remove("ME_REDACT_DENYLIST_FILE")
        .args([
            "--db",
            db.to_str().unwrap(),
            "consolidate",
            "--backend",
            "llm",
        ])
        .output()
        .unwrap();
    assert!(
        !out.status.success(),
        "llm backend without --llm-url must fail"
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("--llm-url"),
        "stderr names the missing flag: {stderr}"
    );
}

#[tokio::test]
async fn llm_backend_synthesizes_via_wiremock_end_to_end() {
    let (_dir, db) = create_db().await;
    let server = MockServer::start().await;

    // The proposer asks the model to merge facts 1 and 2.
    let generate_body = serde_json::json!({
        "model": "gemma4:26b",
        "response": r#"{"merges":[{"source_ids":[1,2],"summary":"the sky is blue/azure"}]}"#,
        "done": true,
        "eval_count": 40,
        "prompt_eval_count": 15,
    });
    Mock::given(method("POST"))
        .and(path("/api/generate"))
        .respond_with(ResponseTemplate::new(200).set_body_json(&generate_body))
        .mount(&server)
        .await;
    // The LLM backend embeds its own summary text (dim 4).
    Mock::given(method("POST"))
        .and(path("/v1/embeddings"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "embedding": [0.1, 0.2, 0.3, 0.4]
        })))
        .mount(&server)
        .await;

    let llm_url = format!("{}/api/generate", server.uri());
    let embed_url = format!("{}/v1/embeddings", server.uri());
    let db_str = db.to_str().unwrap().to_owned();

    // A single invocation: the CLI drains the #209 deferral, then runs the LLM backend
    // end-to-end. The deferred attempt never calls the LLM, so exactly one LLM call.
    let res = tokio::task::spawn_blocking(move || {
        let extra = [
            "--backend",
            "llm",
            "--llm-url",
            &llm_url,
            "--llm-model",
            "gemma4:26b",
            "--embed-url",
            &embed_url,
            "--embed-model",
            "mock",
            "--embed-provider",
            "test",
        ];
        run_consolidate(Path::new(&db_str), &extra)
    })
    .await
    .expect("join");

    assert_eq!(res["backend"], "llm");
    assert_eq!(res["outcome"], "ran", "{res}");
    assert_eq!(
        res["applied"]["synthesized"], 1,
        "one merge group → one Synthesize: {res}"
    );
    assert_eq!(res["llm"]["llm_calls"], 1);
    assert_eq!(res["llm"]["eval_count"], 40);
    assert_eq!(res["llm"]["prompt_eval_count"], 15);
}

/// The store is stamped by `FakeEmbed` (`mock`/`test`); a summary embedder of another
/// identity is a setup error, refused before the LLM is called (#1062).
#[tokio::test]
async fn llm_backend_refuses_a_summary_embedder_of_another_identity() {
    let (_dir, db) = create_db().await;
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/api/generate"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "response": r#"{"merges":[{"source_ids":[1,2],"summary":"the sky is blue/azure"}]}"#,
            "done": true, "eval_count": 40, "prompt_eval_count": 15
        })))
        .expect(0)
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/v1/embeddings"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "embedding": [0.1, 0.2, 0.3, 0.4]
        })))
        .mount(&server)
        .await;
    let llm_url = format!("{}/api/generate", server.uri());
    let embed_url = format!("{}/v1/embeddings", server.uri());
    let db_str = db.to_str().unwrap().to_owned();

    let out = tokio::task::spawn_blocking(move || {
        Command::cargo_bin("memory-engine-cli")
            .unwrap()
            .env_remove("ME_REDACT_DENYLIST_FILE")
            .args([
                "--db",
                &db_str,
                "--format",
                "json",
                "consolidate",
                "--backend",
                "llm",
                "--llm-url",
                &llm_url,
                "--llm-model",
                "gemma4:26b",
                "--embed-url",
                &embed_url,
                "--embed-model",
                "nomic-embed-text",
            ])
            .output()
            .unwrap()
    })
    .await
    .expect("join");

    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(1), "stderr:\n{stderr}");
    assert!(
        stderr.contains("embedding identity check failed"),
        "stderr:\n{stderr}"
    );
    assert!(out.stdout.is_empty(), "a setup error emits no JSON");

    let engine = memory_engine::MemoryEngine::builder(DIM)
        .path(db)
        .build()
        .unwrap();
    let mut active: Vec<_> = engine
        .list_active_facts(None)
        .await
        .unwrap()
        .iter()
        .map(|f| f.id)
        .collect();
    active.sort_unstable();
    assert_eq!(active, [1, 2, 3], "the three facts active, none added");
}

#[tokio::test]
async fn consolidate_failure_emits_json_and_exits_nonzero() {
    // A consolidate-step failure (here: the embedder returns the wrong dimension) must
    // still print the machine-readable JSON (outcome "failed" + error) on stdout AND
    // exit non-zero — the benchmark's fail-loud contract (never a fake 0).
    let (_dir, db) = create_db().await;
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/api/generate"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "response": r#"{"merges":[{"source_ids":[1,2],"summary":"m"}]}"#,
            "done": true, "eval_count": 10, "prompt_eval_count": 5
        })))
        .mount(&server)
        .await;
    // Wrong dimension (6 != DB's 4) → the embed call fails inside the cycle run.
    Mock::given(method("POST"))
        .and(path("/v1/embeddings"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "embedding": [0.1, 0.2, 0.3, 0.4, 0.5, 0.6]
        })))
        .mount(&server)
        .await;
    let llm_url = format!("{}/api/generate", server.uri());
    let embed_url = format!("{}/v1/embeddings", server.uri());
    let db_str = db.to_str().unwrap().to_owned();

    let out = tokio::task::spawn_blocking(move || {
        Command::cargo_bin("memory-engine-cli")
            .unwrap()
            .env_remove("ME_REDACT_DENYLIST_FILE")
            .args([
                "--db",
                &db_str,
                "--format",
                "json",
                "consolidate",
                "--backend",
                "llm",
                "--llm-url",
                &llm_url,
                "--llm-model",
                "m",
                "--embed-url",
                &embed_url,
                "--embed-model",
                "mock",
                "--embed-provider",
                "test",
            ])
            .output()
            .unwrap()
    })
    .await
    .expect("join");

    assert!(
        !out.status.success(),
        "a consolidate-step failure must exit non-zero"
    );
    let json: Value =
        serde_json::from_slice(&out.stdout).expect("JSON still emitted on stdout despite failure");
    assert_eq!(json["outcome"], "failed", "got: {json}");
    assert!(!json["error"].is_null(), "error detail present: {json}");
}
