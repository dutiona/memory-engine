//! `status` reports the deferred-embedding queue through a read-only connection, without
//! the engine (#1021): it takes no lock, never migrates, and changes nothing.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use assert_cmd::Command;
use memory_engine::types::nightly::{
    NightlyRun, NightlyTrigger, NoSummary, RunNames, RunReport, SegmentName,
};
use memory_engine::types::{Duration, Timestamp};
use memory_engine::{
    AddFactOptions, AddFactRequest, Backoff, CycleDelta, EmbedderError, EmbeddingFingerprint,
    FactType, MemoryEngine, MemoryError, NextEmbedding, Settled, StoreLock,
};
use predicates::prelude::*;
use tempfile::TempDir;

fn cli(db: &Path) -> Command {
    let mut cmd = Command::cargo_bin("memory-engine-cli").unwrap();
    cmd.env_remove("ME_REDACT_DENYLIST_FILE");
    cmd.arg("--db").arg(db);
    cmd
}

/// Take the due item and settle `answer` for it.
async fn settle(engine: &MemoryEngine, answer: memory_engine::Result<Vec<f32>>) -> Settled {
    let NextEmbedding::Due(item) = engine.next_embedding().await.unwrap() else {
        panic!("an item is due");
    };
    engine
        .settle_embedding(
            &item,
            answer,
            &EmbeddingFingerprint::new("mock", "test", 4),
            Backoff::DEFAULT,
        )
        .await
        .unwrap()
}

/// A store with `contents` remembered and waiting for their vectors.
async fn store(contents: &[&str]) -> (TempDir, PathBuf, MemoryEngine) {
    let dir = TempDir::new().unwrap();
    let db = dir.path().join("memory.db");
    let engine = MemoryEngine::builder(4).path(db.clone()).build().unwrap();
    for content in contents {
        engine
            .add_fact_deferred(&AddFactRequest {
                content: (*content).into(),
                fact_type: FactType::Semantic,
                source_event_id: None,
                scope: None,
                opts: None,
            })
            .await
            .unwrap();
    }
    (dir, db, engine)
}

fn stdout_json(cmd: &mut Command) -> serde_json::Value {
    let out = cmd.assert().success().get_output().stdout.clone();
    serde_json::from_slice(&out).unwrap()
}

#[tokio::test]
async fn status_reports_the_queue() {
    let (_dir, db, mut engine) = store(&["embedded", "rejected", "waiting"]).await;
    assert_eq!(
        settle(&engine, Ok(vec![1.0, 0.0, 0.0, 0.0])).await,
        Settled::Embedded
    );
    let rejected = EmbedderError::InputRejected("400".into());
    assert_eq!(
        settle(&engine, Err(MemoryError::from(rejected))).await,
        Settled::Rejected
    );
    let key = EmbedderError::KeyRejected("401 \u{1b}[2J".into());
    assert_eq!(
        settle(&engine, Err(MemoryError::from(key))).await,
        Settled::KeyRejected
    );
    engine.close().await.unwrap();

    cli(&db)
        .arg("status")
        .assert()
        .success()
        .stdout(predicate::str::contains(
            "embedding queue: 1 waiting, oldest 0m; 1 failed",
        ))
        .stdout(
            predicate::str::is_match(r"paused: since \S+: embedder: 401 \\u\{1b\}\[2J").unwrap(),
        )
        .stdout(predicate::str::is_match(r"last embed success: \d{4}-\S+\n").unwrap())
        .stdout(
            predicate::str::is_match(r"last embed error: \S+: embedder: 401 \\u\{1b\}\[2J")
                .unwrap(),
        )
        .stdout(predicate::str::contains('\u{1b}').not());

    let json = stdout_json(cli(&db).args(["--format", "json", "status"]));
    assert_eq!(json["waiting"], 1);
    assert_eq!(json["failed"], 1);
    assert!(json["oldest_age_secs"].as_i64().unwrap() >= 0);
    assert!(json["paused_since"].is_string());
    assert_eq!(json["pause_error"], "embedder: 401 \u{1b}[2J");
    assert!(json["last_success_at"].is_string());
    assert!(json["last_error_at"].is_string());
    assert_eq!(json["last_error"], "embedder: 401 \u{1b}[2J");
    assert_eq!(
        json["skipped"],
        serde_json::json!({}),
        "no skip yet (#1171)"
    );

    cli(&db)
        .args(["--format", "plain", "status"])
        .assert()
        .success()
        .stdout(predicate::str::contains("waiting=1\n"))
        .stdout(predicate::str::contains("failed=1\n"));
}

#[tokio::test]
async fn status_of_an_idle_queue_says_never() {
    let (_dir, db, mut engine) = store(&[]).await;
    engine.close().await.unwrap();
    cli(&db)
        .arg("status")
        .assert()
        .success()
        .stdout(predicate::str::contains(
            "embedding queue: 0 waiting; 0 failed\n",
        ))
        .stdout(predicate::str::contains("paused: no\n"))
        .stdout(predicate::str::contains("last embed success: never\n"))
        .stdout(predicate::str::contains("last embed error: never\n"))
        .stdout(predicate::str::contains(
            "redaction: 0 redacted, 0 stubbed\n",
        ));
    let json = stdout_json(cli(&db).args(["--format", "json", "status"]));
    for key in [
        "oldest_age_secs",
        "paused_since",
        "pause_error",
        "last_success_at",
        "last_error_at",
        "last_error",
    ] {
        assert!(json[key].is_null(), "{key} is null");
    }
}

/// #1024: the store-wide totals of redacted secrets and stubbed activities.
#[tokio::test]
async fn status_reports_the_counters() {
    let aws = format!("AKIA{}", "IOSFODNN7EXAMPLE");
    let ghp = format!("ghp_{}", "0123456789abcdefghij".repeat(2));
    let (_dir, db, mut engine) = store(&[&format!("key {aws}"), &format!("token {ghp}")]).await;
    let dotenv = format!("app/.{}", "env");
    let activity = memory_engine::RecordActivityRequest {
        tool_name: "Read".into(),
        args: serde_json::json!({ "file_path": dotenv }),
        result: None,
        session_id: "s1".into(),
        timestamp: memory_engine::types::Timestamp::now(),
        scope_path: None,
        outcome_class: None,
        touched_paths: vec![dotenv.clone()],
        cwd: None,
    };
    engine
        .record_activity(
            &activity,
            None,
            &memory_engine::ActivityFilterConfig::default(),
        )
        .await
        .unwrap();
    engine.close().await.unwrap();

    cli(&db)
        .arg("status")
        .assert()
        .success()
        .stdout(predicate::str::contains(
            "redaction: 2 redacted, 1 stubbed\n",
        ));
    let json = stdout_json(cli(&db).args(["--format", "json", "status"]));
    assert_eq!(json["redacted"], 2);
    assert_eq!(json["stubbed"], 1);
    cli(&db)
        .args(["--format", "plain", "status"])
        .assert()
        .success()
        .stdout(predicate::str::contains("redacted=2\n"))
        .stdout(predicate::str::contains("stubbed=1\n"));
}

#[tokio::test]
async fn status_runs_beside_a_writer_and_changes_nothing() {
    let (_dir, db, mut engine) = store(&["waiting"]).await;
    engine.close().await.unwrap();
    drop(engine);

    let _held = StoreLock::acquire(&db).unwrap();
    let writer = rusqlite::Connection::open(&db).unwrap();
    writer.execute_batch("BEGIN IMMEDIATE").unwrap();
    let with = |suffix: &str| {
        let mut path = db.clone().into_os_string();
        path.push(suffix);
        PathBuf::from(path)
    };
    // A write lands in the store or its WAL. A WAL reader may itself write a read mark
    // into the shared-memory index, so that file only has to stay.
    let files = || ["", "-wal"].map(|suffix| std::fs::read(with(suffix)).ok());
    let before = files();
    assert!(before.iter().all(Option::is_some), "the WAL exists");
    cli(&db)
        .arg("status")
        .assert()
        .success()
        .stdout(predicate::str::contains("1 waiting"));
    assert_eq!(files(), before);
    assert!(with("-shm").is_file());
    writer.execute_batch("ROLLBACK").unwrap();
}

#[tokio::test]
async fn status_never_migrates_an_older_store() {
    let (_dir, db, mut engine) = store(&[]).await;
    engine.close().await.unwrap();
    drop(engine);
    {
        let conn = rusqlite::Connection::open(&db).unwrap();
        conn.execute_batch(
            "DROP TABLE lifecycle_receipts;
             DROP TABLE lifecycle_segments;
             DROP INDEX idx_events_mcp_call;
             UPDATE config SET value = '17' WHERE key = 'schema_version';",
        )
        .unwrap();
    }
    let before = std::fs::read(&db).unwrap();

    cli(&db)
        .arg("status")
        .assert()
        .failure()
        .code(1)
        .stderr(predicate::str::contains("17").and(predicate::str::contains(
            memory_engine::CURRENT_SCHEMA_VERSION.to_string(),
        )));

    assert_eq!(std::fs::read(&db).unwrap(), before);
    let conn = rusqlite::Connection::open(&db).unwrap();
    let version: String = conn
        .query_row(
            "SELECT value FROM config WHERE key = 'schema_version'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(version, "17");
    let tables: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM sqlite_master WHERE name = 'lifecycle_receipts'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(tables, 0, "never migrated");
}

#[tokio::test]
async fn status_counts_quarantined_events() {
    use memory_engine::types::lifecycle::{BodyFault, Delivery, ParseClass, ParseFailure};

    let (_dir, db, mut engine) = store(&[]).await;
    let now = memory_engine::types::Timestamp::now();
    for id in ["q1", "q2"] {
        let delivery = Delivery {
            machine: "laptop".into(),
            event_id: id.into(),
            time: now,
            seq: 1,
            harness: "claude-code".into(),
            client_version: "1.0.0".into(),
            body_sha256: [1; 32],
            body_size: 3,
            received_at: now,
            home: "unscoped:laptop".into(),
            provenance: serde_json::json!({ "facts": {}, "dropped": {}, "key": null, "rules": 1 }),
        };
        let fault = BodyFault::Parse(ParseFailure {
            class: ParseClass::NotJson,
            line: 1,
            column: 1,
        });
        engine
            .record_lifecycle_event(&delivery, Err(fault), &[])
            .await
            .unwrap();
    }
    engine.close().await.unwrap();

    cli(&db)
        .arg("status")
        .assert()
        .success()
        .stdout(predicate::str::contains("lifecycle: 2 quarantined\n"));
    assert_eq!(
        stdout_json(cli(&db).args(["--format", "json", "status"]))["quarantined"],
        2
    );
    cli(&db)
        .args(["--format", "plain", "status"])
        .assert()
        .success()
        .stdout(predicate::str::contains("quarantined=2\n"));
}

/// The skip totals are read by reason and reach every rendering (#1171): the store's `skip.*` keys,
/// the reader beside a live server, and the CLI's three formats.
#[tokio::test]
async fn status_reports_capture_skips_by_reason() {
    use memory_engine::types::lifecycle::{
        Actor, Content, Delivery, NeutralRecord, Recorded, TASK_NOTIFICATION,
    };

    let (_dir, db, mut engine) = store(&[]).await;
    let now = memory_engine::types::Timestamp::now();
    let delivery = Delivery {
        machine: "laptop".into(),
        event_id: "n1".into(),
        time: now,
        seq: 1,
        harness: "claude-code".into(),
        client_version: "1.0.0".into(),
        body_sha256: [1; 32],
        body_size: 40,
        received_at: now,
        home: "unscoped:laptop".into(),
        provenance: serde_json::json!({ "facts": {}, "dropped": {}, "key": null, "rules": 1 }),
    };
    let notification = NeutralRecord {
        session_id: "s1".into(),
        actor: Actor::Main,
        cwd: None,
        harness_version: None,
        content: Content::Prompt {
            text: Some("<task-notification>\n<task-id>t1</task-id>\n".into()),
        },
    };
    assert!(matches!(
        engine
            .record_lifecycle_event(&delivery, Ok(notification), &[])
            .await
            .unwrap(),
        Recorded::Skipped(TASK_NOTIFICATION)
    ));
    engine.close().await.unwrap();

    let json = stdout_json(cli(&db).args(["--format", "json", "status"]));
    assert_eq!(json["skipped"][TASK_NOTIFICATION], 1, "{json}");
    assert_eq!(json["quarantined"], 0, "a skip is not a quarantine: {json}");
    cli(&db)
        .args(["--format", "plain", "status"])
        .assert()
        .success()
        .stdout(predicate::str::contains("skipped.task-notification=1\n"));
    cli(&db)
        .arg("status")
        .assert()
        .success()
        .stdout(predicate::str::contains("skipped: task-notification 1"));
}

/// A project's memory, captured, with its vector.
async fn captured(engine: &MemoryEngine, content: &str, vector: [f32; 4]) -> i64 {
    let request = AddFactRequest {
        content: content.into(),
        fact_type: FactType::Semantic,
        source_event_id: None,
        scope: Some("user:alice/project:p".into()),
        opts: Some(AddFactOptions {
            metadata: Some(serde_json::json!({ "capture": "final_message" })),
            ..AddFactOptions::default()
        }),
    };
    let declared = EmbeddingFingerprint::new("mock", "test", 4);
    engine
        .add_fact_precomputed(&request, vector.to_vec(), &declared, None)
        .await
        .unwrap()
}

/// An ended segment of the project whose last prompt got no answer.
async fn ended_segment(engine: &MemoryEngine) -> i64 {
    use memory_engine::types::lifecycle::{Actor, Content, Delivery, NeutralRecord};

    let at = Timestamp::from_ymd_hms(2026, 12, 25, 9, 0, 0).unwrap();
    let delivery = Delivery {
        machine: "laptop".into(),
        event_id: "e1".into(),
        time: at,
        seq: 1,
        harness: "claude-code".into(),
        client_version: "1.0.0".into(),
        body_sha256: [0; 32],
        body_size: 100,
        received_at: at,
        home: "user:alice/project:p".into(),
        provenance: serde_json::json!({ "facts": {}, "dropped": {}, "key": null, "rules": 1 }),
    };
    let prompt = NeutralRecord {
        session_id: "0b6c1f".into(),
        actor: Actor::Main,
        cwd: None,
        harness_version: None,
        content: Content::Prompt {
            text: Some("go".into()),
        },
    };
    engine
        .record_lifecycle_event(&delivery, Ok(prompt), &[])
        .await
        .unwrap();
    let later = at + Duration::seconds(3600);
    assert_eq!(engine.end_idle_segments(later).await.unwrap(), 1);
    engine.pending_segments().await.unwrap()[0]
}

fn started() -> Timestamp {
    Timestamp::from_ymd_hms(2026, 12, 26, 1, 15, 0).unwrap()
}

/// What a night kept, and the IDs its report names.
struct Night {
    _dir: TempDir,
    db: PathBuf,
    report: RunReport,
    project: i64,
    other: i64,
    promoted: i64,
    segment: i64,
}

/// A store whose job ran once: a unit of a project, which holds a promotion and a retirement and
/// marks a segment, and a unit of another Home that failed.
async fn night() -> Night {
    let (dir, db, mut engine) = store(&[]).await;
    let mut homes = [0; 3];
    for (home, path) in
        homes
            .iter_mut()
            .zip(["user:alice", "user:alice/project:p", "unscoped:laptop"])
    {
        *home = engine.ensure_scope_path(path).await.unwrap();
    }
    let [user, project, other] = homes;
    for text in ["we build with ninja", "ninja builds it", "use ninja"] {
        captured(&engine, text, [1.0, 0.0, 0.0, 0.0]).await;
    }
    for _ in 0..2 {
        captured(&engine, "the port is 8080", [0.0, 1.0, 0.0, 0.0]).await;
    }
    let segment = ended_segment(&engine).await;

    let mut run = NightlyRun {
        run: started(),
        trigger: NightlyTrigger::Schedule,
        ended_at: None,
        waiting: 0,
    };
    engine.keep_nightly_run(&run).await.unwrap();
    let class = engine.visibility_class(project, user).await.unwrap();
    let unit = engine.prepare_unit(class, run.run).await.unwrap();
    let kept = engine
        .commit_unit(&unit, &[(segment, Some(NoSummary::WentOn))])
        .await
        .unwrap();
    let failed = engine.fail_unit(other, run.run, "storage").await.unwrap();
    run.ended_at = Some(run.run + Duration::seconds(100));
    run.waiting = 1;
    engine.keep_nightly_run(&run).await.unwrap();
    engine.close().await.unwrap();

    let CycleDelta::Promote {
        fact_id: promoted, ..
    } = kept.record.held[0].delta
    else {
        panic!(
            "the three similar memories are a cluster: {:?}",
            kept.record.held
        );
    };
    Night {
        _dir: dir,
        db,
        report: RunReport {
            run,
            units: vec![kept, failed],
            names: RunNames {
                homes: BTreeMap::from([
                    (project, "user:alice/project:p".into()),
                    (other, "unscoped:laptop".into()),
                ]),
                segments: BTreeMap::from([(
                    segment,
                    SegmentName {
                        machine: "laptop".into(),
                        session_id: "0b6c1f".into(),
                        number: 1,
                    },
                )]),
            },
        },
        project,
        other,
        promoted,
        segment,
    }
}

fn stdout(cmd: &mut Command) -> String {
    let out = cmd.assert().success().get_output().stdout.clone();
    String::from_utf8(out).unwrap()
}

#[tokio::test]
async fn status_shows_the_last_run_in_every_format() {
    let night = night().await;
    let Night {
        project,
        other,
        promoted,
        segment,
        ..
    } = night;
    let [unit, failed] = [0, 1].map(|i| night.report.units[i].id.unwrap());

    // The plan's sample, line for line. The unit is the first row kept and the two copies the
    // fourth and fifth memories; which of the three similar ones is promoted is the backend's.
    let table = format!(
        "\
nightly job: last run 2026-12-26T01:15:00Z (schedule), ended 01:16:40Z; 1 segments marked, 1 waiting; 2 units, 1 failed
  user:alice/project:p: 5 read, 0 applied, 2 held, 0 refused, 3 observed
    held 1/0: promote memory {promoted}: the most important of 3 similar memories
    held 1/1: retire memory 5 for memory 4: identical text
    no summary: session 0b6c1f on laptop, segment 1: ended with no final message
  unscoped:laptop: failed: storage
"
    );
    let shown = stdout(cli(&night.db).arg("status"));
    assert!(shown.ends_with(&table), "{shown}");

    let json = stdout_json(cli(&night.db).args(["--format", "json", "status"]));
    assert_eq!(
        json["nightly"],
        serde_json::to_value(&night.report).unwrap()
    );

    let plain = format!(
        "\
nightly.run=2026-12-26T01:15:00+00:00
nightly.trigger=schedule
nightly.ended_at=2026-12-26T01:16:40+00:00
nightly.segments=1
nightly.waiting=1
nightly.units=2
nightly.failed=1
nightly.unit.0.id={unit}
nightly.unit.0.home={project}
nightly.unit.0.home_path=user:alice/project:p
nightly.unit.0.read=5
nightly.unit.0.applied=0
nightly.unit.0.held=2
nightly.unit.0.refused=0
nightly.unit.0.observed=3
nightly.unit.0.more=false
nightly.unit.0.pairs_complete=true
nightly.unit.0.failed=
nightly.unit.0.held.0=promote memory {promoted}: the most important of 3 similar memories
nightly.unit.0.held.1=retire memory 5 for memory 4: identical text
nightly.unit.0.no_summary.{segment}=session 0b6c1f on laptop, segment 1: went_on
nightly.unit.1.id={failed}
nightly.unit.1.home={other}
nightly.unit.1.home_path=unscoped:laptop
nightly.unit.1.read=0
nightly.unit.1.applied=0
nightly.unit.1.held=0
nightly.unit.1.refused=0
nightly.unit.1.observed=0
nightly.unit.1.more=false
nightly.unit.1.pairs_complete=true
nightly.unit.1.failed=storage
"
    );
    let shown = stdout(cli(&night.db).args(["--format", "plain", "status"]));
    assert!(shown.ends_with(&plain), "{shown}");
}

#[tokio::test]
async fn status_says_never_before_the_first_run() {
    let (_dir, db, mut engine) = store(&[]).await;
    engine.close().await.unwrap();
    let shown = stdout(cli(&db).arg("status"));
    assert!(shown.ends_with("\nnightly job: never ran\n"), "{shown}");
    let json = stdout_json(cli(&db).args(["--format", "json", "status"]));
    assert_eq!(json.get("nightly"), Some(&serde_json::Value::Null));
    let shown = stdout(cli(&db).args(["--format", "plain", "status"]));
    assert!(shown.ends_with("\nnightly.run=\n"), "{shown}");
}

#[tokio::test]
async fn status_says_a_run_did_not_finish() {
    let (_dir, db, mut engine) = store(&[]).await;
    let run = NightlyRun {
        run: started(),
        trigger: NightlyTrigger::Request,
        ended_at: None,
        waiting: 0,
    };
    engine.keep_nightly_run(&run).await.unwrap();
    engine.close().await.unwrap();

    let shown = stdout(cli(&db).arg("status"));
    assert!(
        shown.ends_with(
            "\nnightly job: last run 2026-12-26T01:15:00Z (request), did not finish; \
             0 segments marked, 0 waiting; 0 units, 0 failed\n"
        ),
        "{shown}"
    );
    let json = stdout_json(cli(&db).args(["--format", "json", "status"]));
    assert!(json["nightly"]["run"]["ended_at"].is_null(), "{json}");
    let shown = stdout(cli(&db).args(["--format", "plain", "status"]));
    assert!(shown.contains("\nnightly.ended_at=\n"), "{shown}");
}

/// #1356: what became of the author denylist at the server's last start, in the three formats.
#[tokio::test]
async fn status_reports_the_state_of_the_list_of_hidden_names() {
    use memory_engine::{DenylistAtStart, DenylistState};

    let names = |in_effect, ignored| DenylistState::Names { in_effect, ignored };
    let (_dir, db, mut engine) = store(&[]).await;
    engine.close().await.unwrap();
    let plain = |db: &Path| {
        let out = cli(db)
            .args(["--format", "plain", "status"])
            .assert()
            .success();
        String::from_utf8(out.get_output().stdout.clone()).unwrap()
    };
    cli(&db)
        .arg("status")
        .assert()
        .success()
        .stdout(predicate::str::contains("hidden names").not());
    let json = stdout_json(cli(&db).args(["--format", "json", "status"]));
    assert!(json["hidden_names"].is_null(), "{json}");
    assert!(plain(&db).contains("hidden_names.state=\n"));

    let started_at = Timestamp::from_ymd_hms(2026, 12, 28, 18, 0, 0).unwrap();
    let shown = started_at.to_rfc3339();
    for (denylist, table, state, counts) in [
        (names(12, 0), "12", "names", ("12", "0")),
        (
            names(11, 1),
            "11, 1 ignored (shorter than 4 bytes)",
            "names",
            ("11", "1"),
        ),
        (DenylistState::Empty, "none", "empty", ("", "")),
        (DenylistState::NotSet, "none", "not_set", ("", "")),
        (
            DenylistState::Unreadable,
            "the list could not be read, built-in rules only",
            "unreadable",
            ("", ""),
        ),
    ] {
        let mut engine = MemoryEngine::builder(4).path(db.clone()).build().unwrap();
        let record = DenylistAtStart {
            denylist,
            started_at,
        };
        engine.record_denylist_state(&record).await.unwrap();
        engine.close().await.unwrap();
        drop(engine);
        cli(&db)
            .arg("status")
            .assert()
            .success()
            .stdout(predicate::str::contains(format!(
                "hidden names: {table} (server start {shown})\n"
            )));
        let json = stdout_json(cli(&db).args(["--format", "json", "status"]));
        assert_eq!(json["hidden_names"]["state"], state, "{json}");
        assert_eq!(
            json["hidden_names"]["in_effect"]
                .as_u64()
                .map(|n| n.to_string()),
            Some(counts.0.to_owned()).filter(|n| !n.is_empty())
        );
        let plain = plain(&db);
        for line in [
            format!("hidden_names.state={state}\n"),
            format!("hidden_names.in_effect={}\n", counts.0),
            format!("hidden_names.ignored={}\n", counts.1),
            format!("hidden_names.started_at={shown}\n"),
        ] {
            assert!(plain.contains(&line), "{line}{plain}");
        }
    }
}

/// Each machine's memory files in every format, until the machine is erased (#1432).
#[tokio::test]
async fn status_reports_each_machines_memory_files() {
    use memory_engine::{MemoryFile, MemoryFolder};

    let (_dir, db, mut engine) = store(&[]).await;
    let now = Timestamp::now();
    let folder = |machine: &str, folder: &str, files: &[(&str, &[u8])]| MemoryFolder {
        machine: machine.into(),
        folder: folder.into(),
        home: "user:alice/project:demo".into(),
        harness: "claude-code".into(),
        client_version: "0.6.0".into(),
        provenance: serde_json::json!({ "facts": {}, "dropped": {}, "key": null, "rules": 1 }),
        sent_at: now,
        received_at: now,
        files: Some(
            files
                .iter()
                .map(|(name, text)| MemoryFile {
                    name: (*name).into(),
                    mtime: now,
                    bytes: Some(text.to_vec()),
                })
                .collect(),
        ),
    };
    for sent in [
        folder("laptop", "a1", &[("a.md", b"one"), ("b.md", b"\xff")]),
        folder("laptop", "b2", &[("a.md", b"two")]),
        folder("desktop", "a1", &[]),
    ] {
        engine.sync_memory_folder(sent, &[]).await.unwrap();
    }
    engine.close().await.unwrap();

    let json = stdout_json(cli(&db).args(["--format", "json", "status"]));
    let laptop = &json["memory_files"]["laptop"];
    assert_eq!(
        (&laptop["in_step"], &laptop["refused"]),
        (&2.into(), &1.into())
    );
    assert_eq!(laptop["last_sent_at"], now.to_rfc3339());
    cli(&db)
        .args(["--format", "plain", "status"])
        .assert()
        .success()
        .stdout(predicate::str::contains("memory_files.laptop.in_step=2\n"))
        .stdout(predicate::str::contains("memory_files.desktop.in_step=0\n"));
    cli(&db)
        .args(["erase", "--machine", "laptop"])
        .assert()
        .success();
    cli(&db)
        .arg("status")
        .assert()
        .success()
        .stdout(predicate::str::contains("memory files, desktop: 0 in step"))
        .stdout(predicate::str::contains("laptop").not());
}
