//! `bootstrap` as its user runs it (#1172): a preview with nothing set up, the import, and what it says
//! when the embedder fails.

use std::path::{Path, PathBuf};
use std::process::Output;

use assert_cmd::Command;
use serde_json::{Value, json};
use tempfile::TempDir;
use wiremock::matchers::{body_string_contains, method};
use wiremock::{Mock, MockServer, ResponseTemplate};

/// Nothing listens there.
const NO_EMBEDDER: &str = "http://127.0.0.1:9/v1/embeddings";

const KEY: &str = "AKIAIOSFODNN7EXAMPLE";
const NAME: &str = "Zanzibarquill";

/// A directory with one log of three turns, and a store path beside it.
struct Setup {
    dir: TempDir,
    logs: PathBuf,
    db: PathBuf,
}

impl Setup {
    fn new() -> Self {
        let dir = TempDir::new().unwrap();
        let logs = dir.path().join("logs");
        let project = logs.join(format!("-work-{NAME}"));
        std::fs::create_dir_all(&project).unwrap();
        let answers = ["The kestrel nests.", "The heron waits.", "The wren sings."];
        let log: String = answers
            .iter()
            .enumerate()
            .flat_map(|(n, answer)| {
                let entry = |kind: &str, id: String, second: usize, message: Value| {
                    json!({
                        "type": kind, "uuid": id, "sessionId": "s1", "message": message,
                        "timestamp": format!("2026-03-19T10:00:{second:02}Z"),
                    })
                    .to_string()
                        + "\n"
                };
                [
                    entry("user", format!("u{n}"), 2 * n, json!({ "content": format!("{KEY}? {NAME}?") })),
                    entry("assistant", format!("a{n}"), 2 * n + 1, json!({
                        "id": format!("m{n}"), "stop_reason": "end_turn",
                        "content": [{ "type": "text", "text": format!("{answer} {NAME}, {KEY}.") }],
                    })),
                ]
            })
            .collect();
        std::fs::write(project.join("s1.jsonl"), log).unwrap();
        std::fs::write(dir.path().join("denylist"), NAME).unwrap();
        let db = dir.path().join("memory.db");
        Self { dir, logs, db }
    }

    /// `bootstrap` over the log, with `args`.
    fn run(&self, args: &[&str]) -> Output {
        cli()
            .env("ME_REDACT_DENYLIST_FILE", self.dir.path().join("denylist"))
            .arg("--db")
            .arg(&self.db)
            .args([
                "--format",
                "json",
                "bootstrap",
                "--scope",
                "history",
                "--jsonl-dir",
            ])
            .arg(&self.logs)
            .args(args)
            .output()
            .unwrap()
    }

    fn create(&self, url: &str) -> Output {
        self.run(&[
            "--create",
            "--embed-dim",
            "4",
            "--embed-url",
            url,
            "--embed-model",
            "m",
        ])
    }

    fn count(&self, sql: &str) -> i64 {
        let conn = rusqlite::Connection::open(&self.db).unwrap();
        conn.query_row(sql, [], |row| row.get(0)).unwrap()
    }
}

/// The CLI, blind to what the environment of the test sets for it.
fn cli() -> Command {
    let mut cli = Command::cargo_bin("memory-engine-cli").unwrap();
    for (name, _) in std::env::vars_os() {
        if name.to_string_lossy().starts_with("MEMORY_ENGINE_") {
            cli.env_remove(name);
        }
    }
    cli.env_remove("ME_REDACT_DENYLIST_FILE");
    cli
}

fn stderr(output: &Output) -> String {
    String::from_utf8_lossy(&output.stderr).into_owned()
}

/// The JSON of a run that succeeded.
fn report(output: &Output) -> Value {
    assert!(output.status.success(), "{}", stderr(output));
    serde_json::from_slice(&output.stdout).unwrap()
}

fn vector() -> ResponseTemplate {
    ResponseTemplate::new(200)
        .set_body_json(json!({ "data": [{ "embedding": [0.1, 0.2, 0.3, 0.4] }] }))
}

/// An embedder that answers every text, but for those holding `word`, which get `status`.
async fn embedder(refused: Option<(&str, u16)>) -> (MockServer, String) {
    let server = MockServer::start().await;
    if let Some((word, status)) = refused {
        Mock::given(method("POST"))
            .and(body_string_contains(word))
            .respond_with(ResponseTemplate::new(status))
            .with_priority(1)
            .mount(&server)
            .await;
    }
    Mock::given(method("POST"))
        .respond_with(vector())
        .mount(&server)
        .await;
    let url = format!("{}/v1/embeddings", server.uri());
    (server, url)
}

fn files_in(dir: &Path) -> Vec<String> {
    let mut names: Vec<String> = std::fs::read_dir(dir)
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    names.sort();
    names
}

#[test]
fn a_preview_needs_no_store_and_no_embedder() {
    let setup = Setup::new();
    let before = files_in(setup.dir.path());
    let preview = report(&setup.run(&["--dry-run"]));
    assert_eq!(preview["dry_run"], true);
    assert_eq!(preview["totals"]["created"], 3, "{preview}");
    assert_eq!(preview["totals"]["events"], 6);
    assert_eq!(preview["files"][0]["sample"][0]["kind"], "prompt");
    assert_eq!(files_in(setup.dir.path()), before, "no file appears");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_preview_leaves_an_existing_store_unchanged() {
    let setup = Setup::new();
    let (_server, url) = embedder(None).await;
    report(&setup.create(&url));
    // The log grows by one turn.
    let log = setup.logs.join(format!("-work-{NAME}/s1.jsonl"));
    let grown = std::fs::read_to_string(&log).unwrap();
    let turn: String = grown
        .lines()
        .take(2)
        .map(|l| l.replace("0\"", "9\"") + "\n")
        .collect();
    std::fs::write(&log, grown + &turn).unwrap();

    let rows = || {
        [
            "events",
            "facts",
            "lifecycle_receipts",
            "embed_queue",
            "activities",
            "scopes",
        ]
        .map(|table| setup.count(&format!("SELECT COUNT(*) FROM {table}")))
    };
    let snapshot = || {
        let names = files_in(setup.dir.path());
        names
            .iter()
            .filter(|name| name.contains("snapshot"))
            .map(|name| std::fs::read(setup.dir.path().join(name)).unwrap())
            .collect::<Vec<_>>()
    };
    let before = (rows(), snapshot());
    let preview = report(&setup.run(&["--dry-run"]));
    assert_eq!(preview["totals"]["events"], 2, "{preview}");
    assert_eq!((rows(), snapshot()), before);
}

#[test]
fn a_preview_of_an_older_store_asks_for_migrate() {
    let setup = Setup::new();
    drop(
        memory_engine::MemoryEngine::builder(4)
            .path(&setup.db)
            .build()
            .unwrap(),
    );
    let conn = rusqlite::Connection::open(&setup.db).unwrap();
    conn.execute(
        "UPDATE config SET value = '18' WHERE key = 'schema_version'",
        [],
    )
    .unwrap();
    drop(conn);
    let output = setup.run(&["--dry-run"]);
    assert!(!output.status.success());
    assert!(
        stderr(&output).contains("run migrate first"),
        "{}",
        stderr(&output)
    );
    assert_eq!(
        setup.count("SELECT CAST(value AS INTEGER) FROM config WHERE key = 'schema_version'"),
        18
    );
}

/// The memories are kept, and the command printed embeds them.
#[tokio::test(flavor = "multi_thread")]
async fn an_unreachable_embedder_exits_1_and_the_printed_command_goes_on() {
    let setup = Setup::new();
    let output = setup.create(NO_EMBEDDER);
    let said = stderr(&output);
    assert_eq!(output.status.code(), Some(1), "{said}");
    assert!(
        said.contains("3 memories are stored and wait for their vectors"),
        "{said}"
    );
    assert_eq!(setup.count("SELECT COUNT(*) FROM embed_queue"), 3);

    let again = said
        .lines()
        .find_map(|l| l.split_once("run: memory-engine-cli "))
        .unwrap()
        .1;
    assert!(
        !again.contains("--create") && !again.contains("--embed-dim"),
        "{again}"
    );
    let (_server, url) = embedder(None).await;
    let shell = format!("$CLI {}", again.replace(NO_EMBEDDER, &url));
    let output = std::process::Command::new("sh")
        .args(["-c", &shell])
        .env("CLI", assert_cmd::cargo::cargo_bin("memory-engine-cli"))
        .env("ME_REDACT_DENYLIST_FILE", setup.dir.path().join("denylist"))
        .output()
        .unwrap();
    let done = report(&output);
    assert_eq!(done["totals"]["unchanged"], 1, "{done}");
    assert_eq!(setup.count("SELECT COUNT(*) FROM embed_queue"), 0);
}

#[tokio::test(flavor = "multi_thread")]
async fn one_refused_text_does_not_stop_the_others_and_is_counted() {
    let setup = Setup::new();
    let (_server, url) = embedder(Some(("heron", 400))).await;
    let output = setup.create(&url);
    assert!(output.status.success(), "{}", stderr(&output));
    assert!(
        stderr(&output).contains("refused 1 memories for good"),
        "{}",
        stderr(&output)
    );
    assert_eq!(
        setup.count("SELECT COUNT(*) FROM embed_queue WHERE failed_at IS NOT NULL"),
        1
    );
    assert_eq!(setup.count("SELECT COUNT(*) FROM embed_queue"), 1);
}

/// An embedder that fails one text goes on; one that fails them all is not asked for every text.
/// Beside a note, an activity log is no memory, and the command names it (#1383).
#[test]
fn an_activity_log_is_named_and_not_a_memory() {
    let dir = tempfile::tempdir().unwrap();
    let entry = "- [2026-03-19 10:00 UTC] (5c0b84dc) Created a.md in b\n";
    std::fs::write(dir.path().join("rule.md"), "Tabs, not spaces.\n").unwrap();
    std::fs::write(
        dir.path().join("activity.md"),
        format!("# activity\n\n{entry}"),
    )
    .unwrap();
    std::fs::write(
        dir.path().join("decisions.md"),
        format!("---\nname: decisions\n---\n{entry}"),
    )
    .unwrap();
    let output = cli()
        .arg("--db")
        .arg(dir.path().join("memory.db"))
        .args([
            "--format",
            "table",
            "bootstrap",
            "--dry-run",
            "--memory-dir",
        ])
        .arg(dir.path())
        .output()
        .unwrap();
    let shown = String::from_utf8_lossy(&output.stdout);
    for line in [
        "activity.md: skipped, a log of dated entries",
        "decisions.md: 1 memories",
        "rule.md: 1 memories",
        "memories: 2 created",
    ] {
        assert!(shown.contains(line), "{line}: {shown}{}", stderr(&output));
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_failed_answer_leaves_only_its_memory_waiting() {
    let setup = Setup::new();
    let (_server, url) = embedder(Some(("heron", 500))).await;
    let output = setup.create(&url);
    assert_eq!(output.status.code(), Some(1));
    assert!(
        stderr(&output).contains("1 memories are stored and wait"),
        "{}",
        stderr(&output)
    );
}

/// A server's store holds one scope per project, where its sessions look (#1172).
#[test]
fn a_bootstrap_of_the_services_store_is_refused_untouched() {
    let setup = Setup::new();
    drop(
        memory_engine::MemoryEngine::builder(4)
            .path(&setup.db)
            .build()
            .unwrap(),
    );
    let conn = rusqlite::Connection::open(&setup.db).unwrap();
    conn.execute_batch(
        "INSERT INTO events (timestamp, event_type, source) VALUES ('t', 'memory_op', 'mcp')",
    )
    .unwrap();
    drop(conn);
    let embed = [
        "--embed-url",
        NO_EMBEDDER,
        "--embed-model",
        "m",
        "--embed-dim",
        "4",
    ];
    for args in [&["--dry-run"][..], &embed[..]] {
        let output = setup.run(args);
        assert!(!output.status.success());
        assert!(
            stderr(&output).contains("belongs to the memory service"),
            "{}",
            stderr(&output)
        );
    }
    assert_eq!(setup.count("SELECT COUNT(*) FROM events"), 1);
}

/// `consolidate` and a second run take what the first one wrote.
#[tokio::test(flavor = "multi_thread")]
async fn a_bootstrapped_store_consolidates_and_takes_a_second_bootstrap() {
    let setup = Setup::new();
    let (_server, url) = embedder(None).await;
    report(&setup.create(&url));
    cli()
        .arg("--db")
        .arg(&setup.db)
        .arg("consolidate")
        .assert()
        .success();
    let again = report(&setup.run(&["--embed-url", &url, "--embed-model", "m"]));
    assert_eq!(again["totals"]["events"], 0, "{again}");
}

/// An erasure of the import's machine takes what it created, not a memory it only reinforced.
#[tokio::test(flavor = "multi_thread")]
async fn an_erase_of_the_import_leaves_a_memory_it_reinforced() {
    let setup = Setup::new();
    let engine = memory_engine::MemoryEngine::builder(4)
        .path(&setup.db)
        .build()
        .unwrap();
    engine
        .add_fact_deferred(&memory_engine::AddFactRequest {
            content: "Tabs, not spaces.".into(),
            fact_type: memory_engine::FactType::Semantic,
            source_event_id: None,
            scope: Some("history".into()),
            opts: None,
        })
        .await
        .unwrap();
    drop(engine);
    let notes = setup.dir.path().join("memory");
    std::fs::create_dir(&notes).unwrap();
    std::fs::write(notes.join("tabs.md"), "Tabs, not spaces.\n").unwrap();
    let (_server, url) = embedder(None).await;
    let notes = notes.to_str().unwrap();
    let done = report(&setup.run(&[
        "--memory-dir",
        notes,
        "--embed-url",
        &url,
        "--embed-model",
        "m",
    ]));
    assert_eq!(
        (&done["totals"]["created"], &done["totals"]["reinforced"]),
        (&json!(3), &json!(1))
    );

    cli()
        .arg("--db")
        .arg(&setup.db)
        .args(["erase", "--machine", "bootstrap"])
        .assert()
        .success();
    // What is left is the erasure's own record.
    let sql = "SELECT COUNT(*) FROM events WHERE source = 'backfill'";
    assert_eq!(setup.count(sql), 0);
    let conn = rusqlite::Connection::open(&setup.db).unwrap();
    let left: String = conn
        .query_row("SELECT content FROM facts", [], |row| row.get(0))
        .unwrap();
    assert_eq!(left, "Tabs, not spaces.");
}

/// The guide's own commands, in its order, with the test's paths, dimension and embedder: a preview, the
/// import, a search, a second run, and the import taken back.
#[tokio::test(flavor = "multi_thread")]
async fn the_guides_commands_run_as_printed() {
    let setup = Setup::new();
    let (_server, url) = embedder(None).await;
    let guide = include_str!("../../../docs/usage/bootstrapping-sessions.md");
    let run = |starts: &str| {
        let command: String = guide
            .split("```sh\n")
            .skip(1)
            .flat_map(|block| {
                let block = block.split("\n```").next().unwrap().replace("\\\n", " ");
                block.lines().map(str::to_owned).collect::<Vec<_>>()
            })
            .find(|line| line.starts_with(starts))
            .unwrap_or_else(|| panic!("the guide has no {starts:?}"));
        let command = command
            .replace("memory-engine-cli", "$CLI")
            .replace("memory.db", setup.db.to_str().unwrap())
            .replace("~/.claude/projects", setup.logs.to_str().unwrap())
            .replace("--embed-dim 768", "--embed-dim 4")
            .replace("http://localhost:11434/v1/embeddings", &url)
            .replace("why did we drop the cache", "kestrel");
        let output = std::process::Command::new("sh")
            .args(["-c", &command])
            .env("CLI", assert_cmd::cargo::cargo_bin("memory-engine-cli"))
            .env("ME_REDACT_DENYLIST_FILE", setup.dir.path().join("denylist"))
            .output()
            .unwrap();
        assert!(output.status.success(), "{command}\n{}", stderr(&output));
        String::from_utf8_lossy(&output.stdout).into_owned()
    };
    let preview =
        run("memory-engine-cli --db memory.db bootstrap --jsonl-dir ~/.claude/projects --dry-run");
    assert!(preview.contains("memories: 3 created"), "{preview}");
    assert!(!setup.db.exists());
    let import =
        run("memory-engine-cli --db memory.db bootstrap --jsonl-dir ~/.claude/projects --create");
    assert!(import.contains("memories: 3 created"), "{import}");
    let found = run("memory-engine-cli --db memory.db query");
    assert!(found.contains("The kestrel nests."), "{found}");
    let would = run("memory-engine-cli --db memory.db erase --machine bootstrap --dry-run");
    assert!(would.contains("facts=3"), "{would}");
    assert_eq!(setup.count("SELECT COUNT(*) FROM facts"), 3);
}

/// Neither output of a preview or of an import shows what redaction took out.
#[tokio::test(flavor = "multi_thread")]
async fn planted_secrets_reach_no_output() {
    let setup = Setup::new();
    let (_server, url) = embedder(None).await;
    let table = |args: &[&str]| {
        cli()
            .env("ME_REDACT_DENYLIST_FILE", setup.dir.path().join("denylist"))
            .arg("--db")
            .arg(&setup.db)
            .args(["bootstrap", "--scope", "history", "--jsonl-dir"])
            .arg(&setup.logs)
            .args(args)
            .output()
            .unwrap()
    };
    let write = ["--embed-url", &url, "--embed-model", "m"];
    let outputs = [
        setup.run(&["--dry-run"]),
        table(&["--dry-run"]),
        setup.create(&url),
        table(&write),
    ];
    for output in outputs {
        assert!(output.status.success(), "{}", stderr(&output));
        let shown = String::from_utf8_lossy(&output.stdout).into_owned() + &stderr(&output);
        for planted in [KEY, NAME] {
            assert!(!shown.contains(planted), "{planted} in {shown}");
        }
    }
}
