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
use wiremock::matchers::{method, path};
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

/// An operator listener that answers `route` with `answer`, and 404 elsewhere.
async fn listener(route: &str, answer: ResponseTemplate) -> MockServer {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path(route))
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
    let out = cli()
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
    cli()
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

    let mut cmd = cli();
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
async fn a_unit_whose_near_pairs_were_not_all_listed_says_so() {
    let mut report = report(NightlyTrigger::Request, [Some(17), Some(18)]);
    report.units[0].record.pairs_complete = false;
    let answer = ResponseTemplate::new(200).set_body_json(&report);
    let server = listener("/nightly/run", answer).await;
    let port = server.address().port().to_string();

    cli()
        .args(["nightly", "--operator-port", &port])
        .assert()
        .success()
        .stdout(predicate::str::contains(
            "5 observed; more to read; near pairs not all listed\n",
        ));
    cli()
        .args(["--format", "plain", "nightly", "--operator-port", &port])
        .assert()
        .success()
        .stdout(predicate::str::contains(
            "nightly.unit.0.pairs_complete=false\nnightly.unit.0.failed=\n",
        ));
}

#[tokio::test]
async fn a_busy_and_an_absent_server_are_told_apart() {
    let refused = |port: u16, line: String| {
        cli()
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
