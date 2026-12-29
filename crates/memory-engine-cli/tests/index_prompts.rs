//! `index-prompts`: the first pass over the prompts a store already holds as events (#1352).

use std::path::{Path, PathBuf};

use assert_cmd::Command;
use memory_engine::StoreLock;
use memory_engine::types::{AddFactRequest, FactType};
use predicates::prelude::*;
use tempfile::TempDir;

const PROJECT: &str = "user:u/project:p";
const KEPT: [&str; 2] = [
    "why does the kestrel survey fail on main?",
    "please count the kestrel pairs of the north cliff again",
];

/// A store as an older release left it: one memory, four prompt events (two the rule keeps),
/// and no kept prompt.
async fn store() -> (TempDir, PathBuf) {
    use memory_engine::types::lifecycle::{Actor, Content, Delivery, NeutralRecord};
    let dir = TempDir::new().unwrap();
    let db = dir.path().join("memory.db");
    let mut engine = memory_engine::MemoryEngine::builder(4)
        .path(db.clone())
        .build()
        .unwrap();
    let fingerprint = memory_engine::EmbeddingFingerprint::new("mock", "test", 4);
    engine
        .add_fact_precomputed(
            &AddFactRequest {
                content: "the kestrel nests".into(),
                fact_type: FactType::Semantic,
                source_event_id: None,
                scope: Some("unscoped:laptop".into()),
                opts: None,
            },
            vec![1.0, 0.0, 0.0, 0.0],
            &fingerprint,
            None,
        )
        .await
        .unwrap();
    let texts = [
        KEPT[0],
        "yes",
        "<task-notification>done</task-notification>",
        KEPT[1],
    ];
    for (n, text) in texts.iter().enumerate() {
        let now = memory_engine::types::Timestamp::now();
        let delivery = Delivery {
            machine: "laptop".into(),
            event_id: format!("e{n}"),
            time: now,
            seq: 1,
            harness: "claude-code".into(),
            client_version: "1.0.0".into(),
            body_sha256: [u8::try_from(n).unwrap(); 32],
            body_size: 42,
            received_at: now,
            home: PROJECT.into(),
            provenance: serde_json::json!({ "facts": {}, "dropped": {}, "key": null, "rules": 1 }),
        };
        let record = NeutralRecord {
            session_id: "s".into(),
            actor: Actor::Main,
            cwd: None,
            harness_version: None,
            content: Content::Prompt {
                text: Some((*text).into()),
            },
        };
        engine
            .record_lifecycle_event(&delivery, Ok(record), &[])
            .await
            .unwrap();
    }
    engine.close().await.unwrap();
    drop(engine);
    rusqlite::Connection::open(&db)
        .unwrap()
        .execute("DELETE FROM prompts", [])
        .unwrap();
    (dir, db)
}

fn cli(db: &Path) -> Command {
    let mut cmd = Command::cargo_bin("memory-engine-cli").unwrap();
    cmd.env_remove("ME_REDACT_DENYLIST_FILE");
    cmd.arg("--db").arg(db);
    cmd
}

fn kept(db: &Path) -> Vec<String> {
    let conn = rusqlite::Connection::open(db).unwrap();
    let mut stmt = conn
        .prepare("SELECT content FROM prompts ORDER BY event_id")
        .unwrap();
    stmt.query_map([], |r| r.get(0))
        .unwrap()
        .collect::<rusqlite::Result<_>>()
        .unwrap()
}

/// Both streams of a run, as text.
fn said(cmd: &mut Command) -> String {
    let out = cmd.assert().success().get_output().clone();
    String::from_utf8(out.stdout).unwrap() + &String::from_utf8(out.stderr).unwrap()
}

/// The dry run prints counts and no text, in the three formats, and writes nothing; the write
/// then keeps exactly what the dry run counted.
#[tokio::test]
async fn index_prompts_dry_run_shows_counts_and_no_text() {
    let (_dir, db) = store().await;
    let table = said(cli(&db).args(["index-prompts", "--dry-run"]));
    assert!(
        table.contains("4 prompt events without a row: would keep 2, skipped 2"),
        "{table}"
    );
    assert!(table.contains("skipped: markup 1, too_short 1"), "{table}");
    assert!(
        table.contains("opens: plain 3, tag task-notification 1"),
        "{table}"
    );
    let plain = said(cli(&db).args(["--format", "plain", "index-prompts", "--dry-run"]));
    assert!(
        plain.contains("dry_run=true\nevents=4\nkept=2\n"),
        "{plain}"
    );
    assert!(plain.contains("skipped.too_short=1\n"), "{plain}");
    let json = said(cli(&db).args(["--format", "json", "index-prompts", "--dry-run"]));
    for out in [&table, &plain, &json] {
        for word in ["kestrel", "survey", "cliff", "done"] {
            assert!(!out.contains(word), "a prompt's text in the output: {out}");
        }
    }
    assert_eq!(kept(&db).len(), 0, "a dry run writes nothing");

    let written = said(cli(&db).args(["index-prompts"]));
    assert!(
        written.contains("4 prompt events without a row: kept 2, skipped 2"),
        "{written}"
    );
    assert_eq!(kept(&db), KEPT);
    // A second run finds only what the rule does not keep.
    let again = said(cli(&db).args(["index-prompts"]));
    assert!(
        again.contains("2 prompt events without a row: kept 0, skipped 2"),
        "{again}"
    );
    assert_eq!(kept(&db), KEPT);
}

/// It writes the store: beside a running server, which holds the store lock, it is refused,
/// the dry run too.
#[tokio::test]
async fn index_prompts_refuses_beside_a_running_server() {
    let (_dir, db) = store().await;
    let _held = StoreLock::acquire(&db).unwrap();
    for args in [&["index-prompts"][..], &["index-prompts", "--dry-run"]] {
        cli(&db)
            .args(args)
            .assert()
            .failure()
            .stdout("")
            .stderr(predicate::str::contains(
                "stop the memory-engine server first",
            ));
    }
    assert_eq!(kept(&db).len(), 0);
}

/// A denylist that is named and cannot be read stops the run, and the sentence names the file;
/// with no list, or an empty one, it runs under the built-in rules.
#[tokio::test]
async fn a_named_denylist_that_cannot_be_read_stops_it_and_an_empty_one_is_normal() {
    let (dir, db) = store().await;
    let absent = dir.path().join("no-such-list");
    cli(&db)
        .env("ME_REDACT_DENYLIST_FILE", &absent)
        .args(["index-prompts"])
        .assert()
        .failure()
        .stdout("")
        .stderr(predicate::str::contains(
            "failed to load the author denylist",
        ))
        .stderr(predicate::str::contains("no-such-list"));
    assert_eq!(kept(&db).len(), 0);

    let empty = dir.path().join("empty-list");
    std::fs::write(&empty, "").unwrap();
    let out = said(
        cli(&db)
            .env("ME_REDACT_DENYLIST_FILE", &empty)
            .args(["index-prompts"]),
    );
    assert!(out.contains("0 hidden names"), "{out}");
    assert_eq!(kept(&db), KEPT);
}

/// A name listed today is hidden in a prompt stored before it was listed.
#[tokio::test]
async fn a_listed_name_is_hidden_in_what_index_prompts_keeps() {
    let (dir, db) = store().await;
    let list = dir.path().join("list");
    std::fs::write(&list, "kestrel\n").unwrap();
    said(
        cli(&db)
            .env("ME_REDACT_DENYLIST_FILE", &list)
            .args(["index-prompts"]),
    );
    assert_eq!(
        kept(&db),
        [
            "why does the [REDACTED:denylist] survey fail on main?",
            "please count the [REDACTED:denylist] pairs of the north cliff again",
        ]
    );
}
