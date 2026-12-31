//! `nightly` asks the running server and opens no store (#1289). A `wiremock` server stands for
//! the server's operator listener and answers with the types the server serializes.

use std::collections::BTreeMap;
use std::net::TcpListener;

use assert_cmd::Command;
use memory_engine::types::Timestamp;
use memory_engine::types::nightly::{
    NightlyRun, NightlyTrigger, NoSummary, ReportedDelta, RunNames, RunReport, RunUnit,
    SegmentName, UnitRecord,
};
use memory_engine::{CycleDelta, MemoryEngine, PromotionProvenance, StoreLock};
use predicates::prelude::*;
use tempfile::TempDir;
use wiremock::matchers::{header, method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

/// The plan's sample, verbatim.
const SAMPLE: &str = "\
nightly job: last run 2026-12-26T01:15:00Z (schedule), ended 01:16:40Z; 14 segments marked, 1 waiting; 2 units, 1 failed
  user:alice/project:p: 41 read, 0 applied, 2 held, 0 refused, 5 observed; more to read
    held 17/0: promote memory 812: the most important of 4 similar memories
    held 17/1: retire memory 77 for memory 45: identical text
    no summary: session 0b6c1f on laptop, segment 3: ended on an error
  unscoped:laptop: failed: storage
";

/// The CLI with no store, port or proxy inherited from the environment.
fn cli() -> Command {
    let mut cmd = Command::cargo_bin("memory-engine-cli").unwrap();
    for variable in [
        "MEMORY_ENGINE_DB",
        "MEMORY_MCP_OPERATOR_PORT",
        "HTTP_PROXY",
        "http_proxy",
        "ALL_PROXY",
        "all_proxy",
        "NO_PROXY",
        "no_proxy",
    ] {
        cmd.env_remove(variable);
    }
    cmd
}

/// The key a server would have published beside the store of [`asking`].
const KEY: &str = "5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a";

/// A store's path with an operator key beside it, as a running server leaves it (#1396).
fn keyed_store() -> &'static std::path::Path {
    static STORE: std::sync::OnceLock<(TempDir, std::path::PathBuf)> = std::sync::OnceLock::new();
    let (_, db) = STORE.get_or_init(|| {
        let dir = TempDir::new().unwrap();
        let db = dir.path().join("memory.db");
        std::fs::write(
            memory_engine::operator_key_path(&db).unwrap(),
            format!("{KEY}\n"),
        )
        .unwrap();
        (dir, db)
    });
    db
}

/// [`cli`] on the store of [`keyed_store`]: what a request to the server needs.
fn asking() -> Command {
    let mut cmd = cli();
    cmd.arg("--db").arg(keyed_store());
    cmd
}

/// An operator listener that answers `route` with `answer` to a caller that sends the store's
/// key, and 404 elsewhere.
async fn listener(route: &str, answer: ResponseTemplate) -> MockServer {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path(route))
        .and(header("authorization", format!("Bearer {KEY}").as_str()))
        .respond_with(answer)
        .mount(&server)
        .await;
    server
}

async fn asked(server: &MockServer) -> Vec<String> {
    let requests = server.received_requests().await.unwrap();
    requests.iter().map(|r| r.url.path().to_owned()).collect()
}

/// A port with nothing listening on it.
fn dead_port() -> u16 {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    listener.local_addr().unwrap().port()
}

fn at(hour: u8, minute: u8, second: u8) -> Timestamp {
    Timestamp::from_ymd_hms(2026, 12, 26, hour, minute, second).unwrap()
}

fn record(home: i64) -> UnitRecord {
    UnitRecord {
        run: at(1, 15, 0).to_utc_micros(),
        home,
        backend: "dbscan-v1".into(),
        started_at: at(1, 15, 1),
        ended_at: at(1, 16, 0),
        failed: None,
        read: Vec::new(),
        more: false,
        segments: Vec::new(),
        no_summary: Vec::new(),
        applied: Vec::new(),
        held: Vec::new(),
        refused: Vec::new(),
        observed: Vec::new(),
        observed_total: 0,
        pairs_complete: true,
    }
}

/// The run of the plan's sample: two units, the second failed.
fn report(trigger: NightlyTrigger, ids: [Option<i64>; 2]) -> RunReport {
    let provenance = PromotionProvenance {
        source_count: 4,
        session_count: 1,
        date_range_start: at(0, 0, 0),
        date_range_end: at(1, 0, 0),
        confidence: 0.9,
        method_version: "dbscan-v1".into(),
        representative_ids: vec![812],
    };
    let held = |delta, ground: &str| ReportedDelta {
        delta,
        ground: ground.into(),
        before: None,
    };
    let mut first = record(3);
    first.read = (1..=41).collect();
    first.more = true;
    first.segments = (1..=14).collect();
    first.no_summary = vec![(3, NoSummary::Error)];
    first.held = vec![
        held(
            CycleDelta::Promote {
                fact_id: 812,
                provenance,
            },
            "the most important of 4 similar memories",
        ),
        held(
            CycleDelta::Supersede {
                old_id: 77,
                new_id: 45,
            },
            "identical text",
        ),
    ];
    first.observed_total = 5;
    let mut second = record(4);
    second.failed = Some("storage".into());
    RunReport {
        run: NightlyRun {
            run: at(1, 15, 0),
            trigger,
            ended_at: Some(at(1, 16, 40)),
            waiting: 1,
        },
        units: vec![
            RunUnit {
                id: ids[0],
                record: first,
            },
            RunUnit {
                id: ids[1],
                record: second,
            },
        ],
        names: RunNames {
            homes: BTreeMap::from([
                (3, "user:alice/project:p".into()),
                (4, "unscoped:laptop".into()),
            ]),
            segments: BTreeMap::from([(
                3,
                SegmentName {
                    machine: "laptop".into(),
                    session_id: "0b6c1f".into(),
                    number: 3,
                },
            )]),
        },
    }
}

#[tokio::test]
async fn nightly_runs_beside_a_held_store_lock() {
    let dir = TempDir::new().unwrap();
    let db = dir.path().join("memory.db");
    drop(MemoryEngine::builder(4).path(db.clone()).build().unwrap());
    std::fs::write(memory_engine::operator_key_path(&db).unwrap(), KEY).unwrap();
    let _held = StoreLock::acquire(&db).unwrap();
    let report = report(NightlyTrigger::Schedule, [Some(17), Some(18)]);
    let answer = ResponseTemplate::new(200).set_body_json(&report);
    let server = listener("/nightly/run", answer).await;
    let port = server.address().port().to_string();

    cli()
        .arg("--db")
        .arg(&db)
        .args(["nightly", "--operator-port", &port])
        .assert()
        .success()
        .stdout(SAMPLE);
    let out = asking()
        .args(["--format", "json", "nightly", "--operator-port", &port])
        .assert()
        .success()
        .get_output()
        .stdout
        .clone();
    assert_eq!(serde_json::from_slice::<RunReport>(&out).unwrap(), report);

    // The server takes no body and refuses a request that names an origin.
    for request in server.received_requests().await.unwrap() {
        assert_eq!(request.body, b"");
        assert!(!request.headers.contains_key("origin"));
    }
    // Every other command still needs its store.
    cli()
        .arg("stats")
        .assert()
        .failure()
        .code(2)
        .stderr(predicate::str::contains("--db <DB>"));
}

#[tokio::test]
async fn a_dry_run_asks_for_a_dry_run() {
    let mut report = report(NightlyTrigger::Request, [None, None]);
    report.run.run = at(23, 59, 0);
    report.run.ended_at = Some(Timestamp::from_ymd_hms(2026, 12, 27, 0, 1, 0).unwrap());
    // What came over the network does not reach the terminal as it is.
    report.units[1].record.failed = Some("storage\u{1b}[2J".into());
    report.units[0].record.pairs_complete = false;
    report.names.homes = BTreeMap::from([(3, "user:\u{1b}[2J".into())]);
    let segment = report.names.segments.get_mut(&3).unwrap();
    segment.session_id = "0b\u{1b}6c".into();
    segment.machine = "lap\ntop".into();
    // A Home and a segment the report does not name go by their IDs.
    report.units[0]
        .record
        .no_summary
        .push((9, NoSummary::WentOn));
    let answer = ResponseTemplate::new(200).set_body_json(&report);
    let server = listener("/nightly/dry-run", answer).await;

    // The server's own variable names the port, and no store is named at all.
    asking()
        .env(
            "MEMORY_MCP_OPERATOR_PORT",
            server.address().port().to_string(),
        )
        .args(["nightly", "--dry-run"])
        .assert()
        .success()
        .stdout(predicate::str::starts_with(
            "nightly job: dry run 2026-12-26T23:59:00Z (request), ended 2026-12-27T00:01:00Z; ",
        ))
        // A dry run marks nothing.
        .stdout(predicate::str::contains(
            "; 14 segments to mark, 1 waiting; ",
        ))
        .stdout(predicate::str::contains(
            "    held dry/0: promote memory 812: ",
        ))
        .stdout(predicate::str::contains(
            "    held dry/1: retire memory 77 for memory 45: identical text\n",
        ))
        .stdout(predicate::str::contains(r"  user:\u{1b}[2J: 41 read, "))
        .stdout(predicate::str::contains(
            "5 observed; more to read; near pairs not all listed\n",
        ))
        .stdout(predicate::str::contains(
            r"    no summary: session 0b\u{1b}6c on lap\ntop, segment 3: ended on an error",
        ))
        .stdout(predicate::str::contains(
            "    no summary: segment row 9: ended with no final message\n",
        ))
        .stdout(predicate::str::contains(
            r"  home 4: failed: storage\u{1b}[2J",
        ))
        .stdout(predicate::str::contains('\u{1b}').not());

    assert_eq!(asked(&server).await, ["/nightly/dry-run"]);
}

#[tokio::test]
async fn a_proxy_in_the_environment_is_ignored() {
    let report = report(NightlyTrigger::Request, [Some(1), Some(2)]);
    let answer = ResponseTemplate::new(200).set_body_json(&report);
    let server = listener("/nightly/run", answer).await;
    // A call sent through this proxy would find nothing there.
    let dead = format!("http://127.0.0.1:{}", dead_port());

    let mut cmd = asking();
    for variable in ["HTTP_PROXY", "http_proxy", "ALL_PROXY", "all_proxy"] {
        cmd.env(variable, &dead);
    }
    cmd.args(["nightly", "--operator-port"])
        .arg(server.address().port().to_string())
        .assert()
        .success();

    assert_eq!(asked(&server).await, ["/nightly/run"]);
}

#[tokio::test]
async fn a_busy_and_an_absent_server_are_told_apart() {
    let refused = |port: u16, line: String| {
        asking()
            .args(["nightly", "--operator-port", &port.to_string()])
            .assert()
            .failure()
            .code(1)
            .stdout("")
            .stderr(line);
    };

    let busy = listener("/nightly/run", ResponseTemplate::new(409)).await;
    refused(
        busy.address().port(),
        "error: a run is already in progress\n".into(),
    );

    let port = dead_port();
    refused(
        port,
        format!("error: no server answers on 127.0.0.1:{port}: is the nightly job on?\n"),
    );

    let answer = ResponseTemplate::new(500).set_body_string("storage");
    let failed = listener("/nightly/run", answer).await;
    refused(
        failed.address().port(),
        "error: the server answered 500 Internal Server Error: storage\n".into(),
    );
}

// --- `nightly list` and `nightly show` (#1365): what the store keeps, read from its file ---

const OLDER: &str = "2026-12-25T01:15:00.000000Z";
const LAST: &str = "2026-12-26T01:15:00.000000Z";

/// What a store of two runs holds.
struct Kept {
    _dir: TempDir,
    db: std::path::PathBuf,
    /// The unit of the older run, which holds one retirement.
    unit: i64,
    /// The copy the proposal retires, a text with a control character in it.
    copy: i64,
    /// The memory it is retired for.
    original: i64,
}

/// A store whose job ran twice. The older run kept one unit, which proposes to retire a captured
/// copy for a remembered memory; the last run kept one failed unit.
async fn kept() -> Kept {
    use memory_engine::types::{AddFactOptions, AddFactRequest, FactType};

    let dir = TempDir::new().unwrap();
    let db = dir.path().join("memory.db");
    let mut engine = MemoryEngine::builder(4).path(db.clone()).build().unwrap();
    let user = engine.ensure_scope_path("user:alice").await.unwrap();
    let project = engine
        .ensure_scope_path("user:alice/project:p")
        .await
        .unwrap();
    let mut ids = [0; 2];
    let texts = ["the port is 8080", "The  port is\t\n8080"];
    for (id, (content, capture)) in ids.iter_mut().zip(texts.into_iter().zip([false, true])) {
        let request = AddFactRequest {
            content: content.into(),
            fact_type: FactType::Semantic,
            source_event_id: None,
            scope: Some("user:alice/project:p".into()),
            opts: Some(AddFactOptions {
                metadata: capture.then(|| serde_json::json!({ "capture": "final_message" })),
                ..AddFactOptions::default()
            }),
        };
        let declared = memory_engine::EmbeddingFingerprint::new("mock", "test", 4);
        *id = engine
            .add_fact_precomputed(&request, vec![0.0, 1.0, 0.0, 0.0], &declared, None)
            .await
            .unwrap();
    }
    let [original, copy] = ids;

    let older = Timestamp::from_ymd_hms(2026, 12, 25, 1, 15, 0).unwrap();
    let class = engine.visibility_class(project, user).await.unwrap();
    let prepared = engine.prepare_unit(class, older).await.unwrap();
    let unit = engine.commit_unit(&prepared, &[]).await.unwrap();
    assert_eq!(unit.record.held.len(), 1, "{:?}", unit.record.held);

    let last = NightlyRun {
        run: at(1, 15, 0),
        trigger: NightlyTrigger::Request,
        ended_at: Some(at(1, 16, 40)),
        waiting: 0,
    };
    engine.keep_nightly_run(&last).await.unwrap();
    engine
        .fail_unit(project, last.run, "storage")
        .await
        .unwrap();
    engine.close().await.unwrap();
    Kept {
        _dir: dir,
        db,
        unit: unit.id.unwrap(),
        copy,
        original,
    }
}

fn read(db: &std::path::Path, format: &str, args: &[&str]) -> String {
    let out = cli()
        .arg("--db")
        .arg(db)
        .args(["--format", format, "nightly"])
        .args(args)
        .assert()
        .success()
        .get_output()
        .stdout
        .clone();
    String::from_utf8(out).unwrap()
}

#[tokio::test]
async fn list_prints_every_kept_run() {
    let kept = kept().await;
    assert_eq!(
        read(&kept.db, "table", &["list"]),
        format!(
            "{LAST}: 1 units, 1 failed, 0 held, 0 observed\n\
             {OLDER}: 1 units, 0 failed, 1 held, 0 observed\n"
        )
    );
    assert_eq!(
        read(&kept.db, "plain", &["list"]),
        format!(
            "run={LAST} units=1 failed=1 held=0 observed=0\n\
             run={OLDER} units=1 failed=0 held=1 observed=0\n"
        )
    );
    let lines: serde_json::Value =
        serde_json::from_str(&read(&kept.db, "json", &["list"])).unwrap();
    assert_eq!(
        lines,
        serde_json::json!([
            { "run": LAST, "units": 1, "failed": 1, "held": 0, "observed": 0, "decided": [] },
            { "run": OLDER, "units": 1, "failed": 0, "held": 1, "observed": 0, "decided": [] },
        ])
    );

    // A store that kept no run says so.
    let dir = TempDir::new().unwrap();
    let empty = dir.path().join("memory.db");
    drop(
        MemoryEngine::builder(4)
            .path(empty.clone())
            .build()
            .unwrap(),
    );
    assert_eq!(
        read(&empty, "table", &["list"]),
        "nightly job: no run kept\n"
    );
    assert_eq!(read(&empty, "plain", &["list"]), "");
}

#[tokio::test]
async fn show_prints_a_run_as_status_prints_the_last() {
    let kept = kept().await;
    let Kept {
        unit,
        copy,
        original,
        ..
    } = kept;
    // The last run, with its own record, as `status` prints it.
    let status = cli()
        .arg("--db")
        .arg(&kept.db)
        .arg("status")
        .assert()
        .success();
    let status = String::from_utf8(status.get_output().stdout.clone()).unwrap();
    let last = read(&kept.db, "table", &["show", LAST]);
    assert_eq!(
        last,
        "nightly job: last run 2026-12-26T01:15:00Z (request), ended 01:16:40Z; 0 segments \
         marked, 0 waiting; 1 units, 1 failed\n  user:alice/project:p: failed: storage\n"
    );
    assert!(status.ends_with(&last), "{status}");

    // An older run has no trigger, end or waiting count left.
    assert_eq!(
        read(&kept.db, "table", &["show", OLDER]),
        format!(
            "nightly job: run {OLDER}; 1 units, 0 failed\n  \
             user:alice/project:p: 2 read, 0 applied, 1 held, 0 refused, 0 observed\n    \
             held {unit}/0: retire memory {copy} for memory {original}: identical text\n"
        )
    );
    let plain = read(&kept.db, "plain", &["show", OLDER]);
    assert!(
        plain.starts_with(&format!(
            "nightly.run={OLDER}\nnightly.units=1\nnightly.failed=0\nnightly.unit.0.id={unit}\n"
        )),
        "{plain}"
    );
    assert!(!plain.contains("nightly.trigger=") && !plain.contains("nightly.waiting="));
    let json: serde_json::Value =
        serde_json::from_str(&read(&kept.db, "json", &["show", OLDER])).unwrap();
    assert_eq!(json["run"], OLDER);
    assert_eq!(json["last"], serde_json::Value::Null);
    assert_eq!(json["units"][0]["id"], unit);
    let json: serde_json::Value =
        serde_json::from_str(&read(&kept.db, "json", &["show", LAST])).unwrap();
    assert_eq!(json["last"]["trigger"], "request");
    // The last run in plain: named by the key that `show` takes, with its own record's lines.
    let plain = read(&kept.db, "plain", &["show", LAST]);
    assert!(
        plain.starts_with(&format!("nightly.run={LAST}\nnightly.trigger=request\n")),
        "{plain}"
    );
}

/// #1396: once the owner has decided, `list` and `show` say the state in place of `held`, and
/// `held` counts what still waits.
#[tokio::test]
async fn list_and_show_say_what_was_decided_and_when() {
    use memory_engine::types::nightly::ProposalAct;

    let kept = kept().await;
    let mut engine = MemoryEngine::builder(4)
        .path(kept.db.clone())
        .build()
        .unwrap();
    let decision = engine
        .decide_proposal(kept.unit, 0, ProposalAct::Reject)
        .await
        .unwrap();
    engine.close().await.unwrap();
    let at = decision.decided_at.to_utc_seconds();
    let (unit, copy, original) = (kept.unit, kept.copy, kept.original);
    let change = format!("retire memory {copy} for memory {original}: identical text");

    assert_eq!(
        read(&kept.db, "table", &["list"]),
        format!(
            "{LAST}: 1 units, 1 failed, 0 held, 0 observed\n\
             {OLDER}: 1 units, 0 failed, 0 held, 0 observed\n  rejected {unit}/0 ({at})\n"
        )
    );
    assert!(read(&kept.db, "plain", &["list"]).ends_with(&format!(
        "run={OLDER} units=1 failed=0 held=0 observed=0\n\
             decision={unit}/0 run={OLDER} state=rejected at={at}\n"
    )));
    assert_eq!(
        read(&kept.db, "table", &["show", OLDER]),
        format!(
            "nightly job: run {OLDER}; 1 units, 0 failed\n  \
             user:alice/project:p: 2 read, 0 applied, 0 held, 0 refused, 0 observed\n    \
             rejected {unit}/0 ({at}): {change}\n"
        )
    );
    let plain = read(&kept.db, "plain", &["show", OLDER]);
    assert!(plain.contains("nightly.unit.0.held=0\n"), "{plain}");
    assert!(
        plain.contains(&format!(
            "nightly.unit.0.rejected.0={change}\nnightly.unit.0.rejected.0.at={at}\n"
        )),
        "{plain}"
    );
    assert!(!plain.contains(".held.0="), "{plain}");
    let address = format!("{unit}/0");
    assert!(
        read(&kept.db, "table", &["show", &address])
            .starts_with(&format!("rejected {address} ({at}): {change}\n"))
    );
    assert!(
        read(&kept.db, "plain", &["show", &address]).contains(&format!("decision=rejected {at}\n"))
    );
}

/// #1416: `status` shows the last run as `nightly show` does: a decided proposal under its
/// state, never as held.
#[tokio::test]
async fn status_says_what_was_decided_on_the_last_run() {
    use memory_engine::types::nightly::{Decision, ProposalAct};

    let kept = kept().await;
    // The run that holds the proposal becomes the last one: the later run's unit goes.
    rusqlite::Connection::open(&kept.db)
        .unwrap()
        .execute("DELETE FROM nightly_units WHERE run = ?1", [LAST])
        .unwrap();
    let older = NightlyRun {
        run: Timestamp::from_ymd_hms(2026, 12, 25, 1, 15, 0).unwrap(),
        trigger: NightlyTrigger::Request,
        ended_at: None,
        waiting: 0,
    };
    // One act by an engine of its own: `status` runs beside no writer here.
    let decide = async |act: ProposalAct| -> Decision {
        let mut engine = MemoryEngine::builder(4)
            .path(kept.db.clone())
            .build()
            .unwrap();
        engine.keep_nightly_run(&older).await.unwrap();
        let decision = engine.decide_proposal(kept.unit, 0, act).await.unwrap();
        engine.close().await.unwrap();
        decision
    };
    let address = format!("{}/0", kept.unit);
    let status = |format: &str| {
        let out = cli()
            .arg("--db")
            .arg(&kept.db)
            .args(["--format", format, "status"])
            .assert()
            .success();
        String::from_utf8(out.get_output().stdout.clone()).unwrap()
    };

    let applied = decide(ProposalAct::Apply).await;
    let at = applied.decided_at.to_utc_seconds();
    let table = status("table");
    assert!(table.contains(", 0 held, "), "{table}");
    assert!(
        table.contains(&format!("applied {address} ({at}): ")),
        "{table}"
    );
    assert!(!table.contains(&format!("held {address}")), "{table}");
    let plain = status("plain");
    assert!(plain.contains("nightly.unit.0.held=0\n"), "{plain}");
    assert!(plain.contains("nightly.unit.0.applied.0="), "{plain}");
    let json: serde_json::Value = serde_json::from_str(&status("json")).unwrap();
    assert_eq!(json["nightly_decided"][&address]["decision"], "applied");
    assert!(json["nightly_decided"][&address]["reverted_at"].is_null());
    // The run's own report still lists what the unit held; the count says what waits.
    assert_eq!(
        json["nightly"]["units"][0]["record"]["held"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
    assert_eq!(json["nightly_held"], 0);

    // Reverted: its own state, with both times.
    let reverted = decide(ProposalAct::Revert).await;
    let undone = reverted.reverted_at.unwrap().to_utc_seconds();
    let table = status("table");
    assert!(
        table.contains(&format!("reverted {address} ({undone}, applied {at}): ")),
        "{table}"
    );
    assert!(table.contains(", 0 held, "), "{table}");
    let plain = status("plain");
    assert!(plain.contains("nightly.unit.0.reverted.0="), "{plain}");
    let json: serde_json::Value = serde_json::from_str(&status("json")).unwrap();
    assert!(json["nightly_decided"][&address]["reverted_at"].is_string());
}

/// #1416: a rejection too, and `status` prints the last run exactly as `nightly show <run>`
/// prints it.
#[tokio::test]
async fn status_shows_a_rejection_as_nightly_show_does() {
    use memory_engine::types::nightly::ProposalAct;

    let kept = kept().await;
    rusqlite::Connection::open(&kept.db)
        .unwrap()
        .execute("DELETE FROM nightly_units WHERE run = ?1", [LAST])
        .unwrap();
    let mut engine = MemoryEngine::builder(4)
        .path(kept.db.clone())
        .build()
        .unwrap();
    let older = NightlyRun {
        run: Timestamp::from_ymd_hms(2026, 12, 25, 1, 15, 0).unwrap(),
        trigger: NightlyTrigger::Request,
        ended_at: None,
        waiting: 0,
    };
    engine.keep_nightly_run(&older).await.unwrap();
    engine
        .decide_proposal(kept.unit, 0, ProposalAct::Reject)
        .await
        .unwrap();
    engine.close().await.unwrap();

    let status = cli()
        .arg("--db")
        .arg(&kept.db)
        .arg("status")
        .assert()
        .success();
    let status = String::from_utf8(status.get_output().stdout.clone()).unwrap();
    assert!(
        status.contains(&format!("rejected {}/0 (", kept.unit)),
        "{status}"
    );
    let shown = read(&kept.db, "table", &["show", OLDER]);
    assert!(status.ends_with(&shown), "{status}\n---\n{shown}");
}

#[tokio::test]
async fn show_prints_a_proposal_with_its_memories() {
    let kept = kept().await;
    let Kept {
        unit,
        copy,
        original,
        ..
    } = kept;
    let address = format!("{unit}/0");
    // The copy to retire, then the memory it is retired for; a control character is escaped.
    assert_eq!(
        read(&kept.db, "table", &["show", &address]),
        format!(
            "held {address}: retire memory {copy} for memory {original}: identical text\n  \
             #{copy} [final message, user:alice/project:p, active] The  port is\\t\\n8080\n  \
             #{original} [remembered, user:alice/project:p, active] the port is 8080\n"
        )
    );
    assert_eq!(
        read(&kept.db, "plain", &["show", &address]),
        format!(
            "proposal={address}\n\
             change=retire memory {copy} for memory {original}: identical text\n\
             memory.0.id={copy}\nmemory.0.state=active\nmemory.0.kind=final message\n\
             memory.0.home=user:alice/project:p\nmemory.0.content=The  port is\\t\\n8080\n\
             memory.1.id={original}\nmemory.1.state=active\nmemory.1.kind=remembered\n\
             memory.1.home=user:alice/project:p\nmemory.1.content=the port is 8080\n"
        )
    );
    let json: serde_json::Value =
        serde_json::from_str(&read(&kept.db, "json", &["show", &address])).unwrap();
    assert_eq!(json["unit"], unit);
    assert_eq!(
        json["memories"][0]["found"]["content"],
        "The  port is\t\n8080"
    );

    // An erased memory is named and marked.
    cli()
        .arg("--db")
        .arg(&kept.db)
        .args(["erase", "--fact", &copy.to_string()])
        .assert()
        .success();
    let erased = read(&kept.db, "table", &["show", &address]);
    assert!(
        erased.contains(&format!("  #{copy} [erased]\n")),
        "{erased}"
    );
    let plain = read(&kept.db, "plain", &["show", &address]);
    assert!(
        plain.contains("memory.0.state=erased\nmemory.1.id="),
        "{plain}"
    );
}

#[tokio::test]
async fn show_refuses_what_it_cannot_find() {
    let kept = kept().await;
    let refused = |what: &str, sentence: String| {
        cli()
            .arg("--db")
            .arg(&kept.db)
            .args(["nightly", "show", what])
            .assert()
            .failure()
            .stdout("")
            .stderr(predicate::str::contains(sentence));
    };
    refused(
        "2026-12-27T01:15:00.000000Z",
        "no kept run 2026-12-27T01:15:00.000000Z".into(),
    );
    refused(
        &format!("{}/1", kept.unit),
        format!("no proposal at {}/1", kept.unit),
    );
    refused("999/0", "no proposal at 999/0".into());
    refused("x/0", "a proposal's address is <unit>/<position>".into());
    refused(
        &format!("{}/-1", kept.unit),
        "a proposal's address is".into(),
    );
}

#[tokio::test]
async fn list_and_show_run_beside_a_writer_and_never_migrate() {
    let kept = kept().await;
    let held = StoreLock::acquire(&kept.db).unwrap();
    assert!(read(&kept.db, "table", &["list"]).starts_with(LAST));
    assert!(read(&kept.db, "table", &["show", OLDER]).starts_with("nightly job: run"));
    drop(held);

    // A store at an older schema is refused by both and left as it was.
    let conn = rusqlite::Connection::open(&kept.db).unwrap();
    conn.execute(
        "UPDATE config SET value = '21' WHERE key = 'schema_version'",
        [],
    )
    .unwrap();
    drop(conn);
    for args in [&["list"][..], &["show", OLDER]] {
        cli()
            .arg("--db")
            .arg(&kept.db)
            .arg("nightly")
            .args(args)
            .assert()
            .failure()
            .stdout("");
    }
    let conn = rusqlite::Connection::open(&kept.db).unwrap();
    let version: String = conn
        .query_row(
            "SELECT value FROM config WHERE key = 'schema_version'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(version, "21");
}

#[tokio::test]
async fn every_nightly_command_needs_the_store() {
    let report = report(NightlyTrigger::Schedule, [Some(17), Some(18)]);
    let answer = ResponseTemplate::new(200).set_body_json(&report);
    let server = listener("/nightly/run", answer).await;
    let port = server.address().port().to_string();
    // A request needs the store's path for the key beside it, and makes no call without it.
    cli()
        .args(["nightly", "--operator-port", &port])
        .assert()
        .failure()
        .stderr(predicate::str::contains("give --db"));
    assert_eq!(asked(&server).await, Vec::<String>::new());
    asking()
        .args(["nightly", "--operator-port", &port])
        .assert()
        .success()
        .stdout(SAMPLE);

    cli()
        .args(["nightly", "list"])
        .assert()
        .failure()
        .stderr(predicate::str::contains("give --db"));
    let kept = kept().await;
    cli()
        .arg("--db")
        .arg(&kept.db)
        .args(["nightly", "--dry-run", "list"])
        .assert()
        .failure()
        .stderr(predicate::str::contains(
            "--dry-run goes with a run request",
        ));
    // No request was made for a read.
    assert_eq!(asked(&server).await, ["/nightly/run"]);
}

/// #1396: the request carries the key that lies beside the store, and a store with no key, or
/// one this user cannot read, sends nothing and names the file.
#[tokio::test]
async fn a_request_carries_the_stores_key() {
    let report = report(NightlyTrigger::Schedule, [Some(17), Some(18)]);
    let answer = ResponseTemplate::new(200).set_body_json(&report);
    let server = listener("/nightly/run", answer).await;
    let port = server.address().port().to_string();
    asking()
        .args(["nightly", "--operator-port", &port])
        .assert()
        .success();
    let sent = server.received_requests().await.unwrap();
    let value = sent[0].headers.get("authorization").unwrap();
    assert_eq!(value.to_str().unwrap(), format!("Bearer {KEY}"));

    let dir = TempDir::new().unwrap();
    let db = dir.path().join("memory.db");
    let key = memory_engine::operator_key_path(&db).unwrap();
    cli()
        .arg("--db")
        .arg(&db)
        .args(["nightly", "--operator-port", &port])
        .assert()
        .failure()
        .code(1)
        .stderr(predicate::str::contains("cannot read the operator key"))
        .stderr(predicate::str::contains(key.to_str().unwrap()))
        .stderr(predicate::str::contains("is the nightly job on"));
    // A server that refuses the key says so in plain words.
    std::fs::write(&key, "another").unwrap();
    cli()
        .arg("--db")
        .arg(&db)
        .args(["nightly", "--operator-port", &port])
        .assert()
        .failure()
        .stderr(predicate::str::contains("404"));
    assert_eq!(
        asked(&server).await.len(),
        2,
        "the store with no key asked nothing"
    );
}

/// #1396: `apply`, `reject` and `revert` ask the server by the proposal's address, print its
/// decision, and give its refusal as the error. A bad address asks nothing.
#[tokio::test]
async fn a_decision_is_asked_of_the_server() {
    let decision = serde_json::json!({
        "unit": 17, "position": 1, "change": "retire", "fact_id": 77, "decision": "applied",
        "decided_at": "2026-12-29T10:00:00Z", "made": 5, "reverted_at": null,
        "trace": { "ground": "identical text", "checks": [] }
    });
    let answer = ResponseTemplate::new(200).set_body_json(&decision);
    let server = listener("/nightly/apply/17/1", answer).await;
    Mock::given(method("POST"))
        .and(path("/nightly/revert/17/1"))
        .respond_with(
            ResponseTemplate::new(409).set_body_string("the proposal is held, not applied"),
        )
        .mount(&server)
        .await;
    let port = server.address().port().to_string();
    let ask = |words: &[&str]| {
        let mut cmd = asking();
        cmd.args(["nightly", "--operator-port", &port]).args(words);
        cmd.assert()
    };

    ask(&["apply", "17/1"])
        .success()
        .stdout("applied 17/1 (2026-12-29T10:00:00Z)\n");
    let mut plain = asking();
    plain
        .args([
            "--format",
            "plain",
            "nightly",
            "--operator-port",
            &port,
            "apply",
            "17/1",
        ])
        .assert()
        .success()
        .stdout("decision=17/1 state=applied at=2026-12-29T10:00:00Z\n");
    ask(&["revert", "17/1"])
        .failure()
        .code(1)
        .stderr(predicate::str::contains(
            "the proposal is held, not applied",
        ));
    // No such proposal: the mock answers 404 for any other address.
    ask(&["reject", "17/2"])
        .failure()
        .stderr(predicate::str::contains("no proposal at 17/2"));
    let before = asked(&server).await.len();
    for wrong in ["17", "17/x", "a/1"] {
        ask(&["apply", wrong])
            .failure()
            .stderr(predicate::str::contains("<unit>/<position>"));
    }
    assert_eq!(
        asked(&server).await.len(),
        before,
        "a bad address asks nothing"
    );
    assert_eq!(
        asked(&server).await,
        [
            "/nightly/apply/17/1",
            "/nightly/apply/17/1",
            "/nightly/revert/17/1",
            "/nightly/reject/17/2"
        ]
    );
}

// --- `nightly next` and `nightly apply --copies` (#1429) ---

/// A store that holds the retirement of [`kept`] and one promotion, with a server's key beside
/// it. Returns the store, the promotion's unit and position, and its memory.
async fn waiting() -> (Kept, String, i64) {
    use memory_engine::types::{AddFactOptions, AddFactRequest, FactType};

    let kept = kept().await;
    let mut engine = MemoryEngine::builder(4)
        .path(kept.db.clone())
        .build()
        .unwrap();
    let mut lead = None;
    for content in ["squash the\tmerge", "one commit a merge", "merge by squash"] {
        let request = AddFactRequest {
            content: content.into(),
            fact_type: FactType::Semantic,
            source_event_id: None,
            scope: Some("user:alice/project:p".into()),
            opts: Some(AddFactOptions::default()),
        };
        let declared = memory_engine::EmbeddingFingerprint::new("mock", "test", 4);
        let id = engine
            .add_fact_precomputed(&request, vec![1.0, 0.0, 0.0, 0.0], &declared, None)
            .await
            .unwrap();
        lead.get_or_insert(id);
    }
    let scope = |path| engine.resolve_scope_path(path).unwrap();
    let (home, user) = (scope("user:alice/project:p"), scope("user:alice"));
    let class = engine.visibility_class(home, user).await.unwrap();
    let unit = engine.prepare_unit(class, at(2, 0, 0)).await.unwrap();
    let unit = engine.commit_unit(&unit, &[]).await.unwrap();
    assert_eq!(unit.record.held.len(), 1, "{:?}", unit.record.held);
    engine.close().await.unwrap();
    std::fs::write(memory_engine::operator_key_path(&kept.db).unwrap(), KEY).unwrap();
    (kept, format!("{}/0", unit.id.unwrap()), lead.unwrap())
}

#[tokio::test]
async fn next_prints_what_waits_with_its_memories() {
    let (kept, address, lead) = waiting().await;
    let ground = "the most important of 3 similar memories";
    assert_eq!(
        read(&kept.db, "table", &["next"]),
        format!(
            "held {address}: promote memory {lead}: {ground}\n  \
             #{lead} [remembered, user:alice/project:p, active] squash the\\tmerge\n  \
             last shown to a session: never\n\
             1 of 1 waiting promotions; 1 identical copies wait: \
             `nightly apply --copies` retires them\n"
        )
    );
    assert_eq!(
        read(&kept.db, "plain", &["next"]),
        format!(
            "proposal={address}\nchange=promote memory {lead}: {ground}\n\
             memory.0.id={lead}\nmemory.0.state=active\nmemory.0.kind=remembered\n\
             memory.0.home=user:alice/project:p\nmemory.0.content=squash the\\tmerge\n\
             shown_at=\npromotions=1\ncopies=1\n"
        )
    );
    let json: serde_json::Value = serde_json::from_str(&read(&kept.db, "json", &["next"])).unwrap();
    assert_eq!(json["next"][0]["memories"][0]["id"], lead);
    assert_eq!(json["promotions"], 1);
    assert_eq!(json["copies"], serde_json::json!([[kept.unit, 0]]));
}

/// Two more captured copies, so that three wait. Returns the addresses in order.
fn three_copies(kept: &Kept) -> Vec<String> {
    let conn = rusqlite::Connection::open(&kept.db).unwrap();
    let record: String = conn
        .query_row(
            "SELECT report FROM nightly_units WHERE id = ?1",
            [kept.unit],
            |row| row.get(0),
        )
        .unwrap();
    let mut record: UnitRecord = serde_json::from_str(&record).unwrap();
    let columns: String = conn
        .query_row(
            "SELECT group_concat(name) FROM pragma_table_info('facts') WHERE name != 'id'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    for _ in 0..2 {
        conn.execute(
            &format!("INSERT INTO facts ({columns}) SELECT {columns} FROM facts WHERE id = ?1"),
            [kept.copy],
        )
        .unwrap();
        let mut held = record.held[0].clone();
        held.delta = memory_engine::CycleDelta::Supersede {
            old_id: conn.last_insert_rowid(),
            new_id: kept.original,
        };
        record.held.push(held);
    }
    conn.execute(
        "UPDATE nightly_units SET report = ?1 WHERE id = ?2",
        rusqlite::params![serde_json::to_string(&record).unwrap(), kept.unit],
    )
    .unwrap();
    (0..3).map(|n| format!("{}/{n}", kept.unit)).collect()
}

/// Each copy is asked for by its address, as `apply` asks. A refused one is named and the others
/// go on; a server that goes away ends the command, which says what was done.
#[tokio::test]
async fn copies_are_applied_one_by_one() {
    let (kept, ..) = waiting().await;
    let copies = three_copies(&kept);
    let applied = |address: &str| {
        let position: usize = address.split_once('/').unwrap().1.parse().unwrap();
        ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "unit": kept.unit, "position": position, "change": "retire", "fact_id": kept.copy,
            "decision": "applied", "decided_at": "2026-12-29T10:00:00Z", "made": 5,
            "reverted_at": null, "trace": {}
        }))
    };
    let route = |address: &str| format!("/nightly/apply/{address}");
    let server = listener(&route(&copies[0]), applied(&copies[0])).await;
    let more = |address: &str, answer| {
        Mock::given(method("POST"))
            .and(path(route(address)))
            .respond_with(answer)
    };
    let changed = ResponseTemplate::new(409).set_body_string("memory 7 changed since the report");
    more(&copies[1], changed).mount(&server).await;
    let last = more(&copies[2], applied(&copies[2]));
    let last = last.mount_as_scoped(&server).await;
    let port = server.address().port().to_string();
    let ask = |format: &str| {
        let mut cmd = cli();
        cmd.arg("--db").arg(&kept.db).args(["--format", format]);
        cmd.args(["nightly", "--operator-port", &port, "apply", "--copies"]);
        cmd.assert()
    };

    ask("table").success().stdout(format!(
        "refused {}: memory 7 changed since the report\n2 applied, 1 refused\n",
        copies[1]
    ));
    let every: Vec<String> = copies.iter().map(|address| route(address)).collect();
    assert_eq!(asked(&server).await, every);
    ask("plain").success().stdout(format!(
        "refused.{}=memory 7 changed since the report\napplied=2\nrefused=1\n",
        copies[1]
    ));
    let json = ask("json").success().get_output().stdout.clone();
    let json: serde_json::Value = serde_json::from_slice(&json).unwrap();
    assert_eq!(json["applied"][1]["position"], 2);
    assert_eq!(
        json["refused"],
        serde_json::json!({ &copies[1]: "memory 7 changed since the report" })
    );

    // The server stops before the last one.
    drop(last);
    more(&copies[2], ResponseTemplate::new(503))
        .mount(&server)
        .await;
    ask("table")
        .failure()
        .code(1)
        .stdout(format!(
            "refused {}: memory 7 changed since the report\n1 applied, 1 refused\n",
            copies[1]
        ))
        .stderr(predicate::str::contains(format!(
            "stopped at {}, 1 not confirmed; run the same command to go on",
            copies[2]
        )))
        .stderr(predicate::str::contains("the server answered 503"));

    // One address or `--copies`, never both and never none.
    for wrong in [&["apply"][..], &["apply", "--copies", "17/1"][..]] {
        let mut cmd = asking();
        cmd.arg("nightly").args(wrong).assert().failure().code(2);
    }
}
