//! The nightly job over the served store (#1289). It gives way to session starts (decision 1):
//! one that arrives during its long read is answered in time, and the run still ends with its
//! unit. And only the operator listener, on loopback, asks for a run (decision 8).

mod common;

use std::time::{Duration, Instant};

use common::{TestServer, fixture, token};
use memory_engine::types::Timestamp;
use memory_engine::types::nightly::{NightlyTrigger, RunReport};
use memory_engine_mcp::nightly::Nightly;
use reqwest::Method;
use serde_json::json;

/// The Home the fixture's session start reads, and another one for the night.
const PROJECT_HOME: &str = "user:alice/project:example.com%2Fexample%2Fproj";
const NIGHT_HOME: &str = "user:alice/project:night";
/// The session-start build deadline (ADR-0020 §10).
const BUILD_MS: u64 = 2_500;
/// A read that does not get the store's one read connection for this long finds it held: far
/// over what a small read takes, far under the night's long one.
const PROBE: Duration = Duration::from_millis(200);

#[tokio::test(flavor = "multi_thread")]
async fn a_start_stops_the_nights_read() {
    let server = TestServer::start_with_read_pool(1).await;
    server.seed(Some(PROJECT_HOME), "kestrel", json!({})).await;
    let template = server
        .seed(Some(NIGHT_HOME), "an old note", json!({}))
        .await;
    server
        .slow_unit_read(template, Duration::from_millis(BUILD_MS + 1_150))
        .await;
    let user = server.engine.ensure_scope_path("user:alice").await.unwrap();
    let night = server.engine.resolve_scope_path(NIGHT_HOME).unwrap();
    // A failed unit puts its Home on the backlog, so the run takes it.
    server
        .engine
        .fail_unit(night, Timestamp::now(), "storage")
        .await
        .unwrap();
    let job = Nightly::new(server.served(), user);
    let run = tokio::spawn(async move { job.run_once(NightlyTrigger::Request, false).await });

    // The night's long read holds the connection when another read cannot have it.
    while tokio::time::timeout(PROBE, server.engine.pending_segments())
        .await
        .is_ok()
    {
        assert!(!run.is_finished(), "the night never read for long");
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    let start = fixture("session-start-resume");
    let answer = server.read_context("laptop", &start, None).await;
    assert_eq!(answer.status_line(), "memory: OK");
    assert!(!run.is_finished(), "the start came during the run");

    let report = run.await.unwrap().unwrap().expect("no other run");
    assert_eq!(report.units.len(), 1);
    let unit = &report.units[0];
    assert!(unit.id.is_some());
    assert_eq!(
        (unit.record.home, unit.record.failed.as_deref()),
        (night, None)
    );
    assert_eq!(unit.record.read, [template]);
}

/// The operator listener's paths: a run, a dry run, and the three decisions (#1396).
const NIGHT_PATHS: [&str; 5] = [
    "/nightly/run",
    "/nightly/dry-run",
    "/nightly/apply/1/0",
    "/nightly/reject/1/0",
    "/nightly/revert/1/0",
];
/// Whether a run has kept its value.
const LAST_RUNS: &str = "SELECT COUNT(*) FROM config WHERE key = 'nightly_last_run'";
const UNITS: &str = "SELECT COUNT(*) FROM nightly_units";

#[tokio::test(flavor = "multi_thread")]
async fn the_machine_listener_never_serves_the_night() {
    let server = TestServer::start_nightly().await;
    for path in NIGHT_PATHS {
        let unknown = server.request(Method::POST, path).send().await.unwrap();
        assert_eq!(unknown.status(), 401, "{path}");
        let request = server.request(Method::POST, path);
        let known = request.bearer_auth(token("laptop")).send().await.unwrap();
        assert_eq!(known.status(), 404, "{path}");
    }
    assert_eq!(server.number(LAST_RUNS), 0);
}

#[tokio::test(flavor = "multi_thread")]
async fn the_operator_listener_serves_nothing_else() {
    let server = TestServer::start_nightly().await;
    let night = server.backlog(NIGHT_HOME).await;
    let others = [
        "/mcp",
        "/lifecycle/events",
        "/lifecycle/context",
        "/backfill/uploads",
    ];
    for path in others {
        let request = server.operator(path).bearer_auth(token("laptop"));
        let answer = request.send().await.unwrap();
        assert_eq!(answer.status(), 404, "{path}");
    }
    for path in NIGHT_PATHS {
        let url = format!("{}{path}", server.operator_url);
        let read = server.client.get(url).bearer_auth(server.operator_key());
        assert_eq!(read.send().await.unwrap().status(), 405, "{path}");
        let with_body = server.operator(path).body("{}").send().await.unwrap();
        assert_eq!(with_body.status(), 413, "{path}");
    }
    assert_eq!(server.number(LAST_RUNS), 0);

    // What it does serve: the answer of a dry run is the only place its reports exist.
    let answer = server.operator("/nightly/dry-run").send().await.unwrap();
    assert_eq!(answer.status(), 200);
    let report: RunReport = answer.json().await.unwrap();
    assert_eq!(report.units.len(), 1);
    assert_eq!(
        (report.units[0].id, report.units[0].record.home),
        (None, night)
    );
    assert_eq!(server.number(LAST_RUNS), 0);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_second_request_during_a_run_is_409() {
    let server = TestServer::start_nightly().await;
    let night = server.backlog(NIGHT_HOME).await;
    let (lock, refused, held) = server.hold_a_run().await;
    assert_eq!(refused.status(), 409);

    drop(lock);
    let answer = held.await.unwrap();
    assert_eq!(answer.status(), 200);
    let report: RunReport = answer.json().await.unwrap();
    assert_eq!(report.run.trigger, NightlyTrigger::Request);
    assert_eq!(report.units.len(), 1);
    assert_eq!(report.units[0].record.home, night);
    assert!(report.units[0].id.is_some());
}

#[tokio::test(flavor = "multi_thread")]
async fn a_client_that_hangs_up_cancels_nothing() {
    let server = TestServer::start_nightly().await;
    server.backlog(NIGHT_HOME).await;
    let (lock, refused, held) = server.hold_a_run().await;
    assert_eq!(refused.status(), 409);

    held.abort();
    assert!(held.await.unwrap_err().is_cancelled());
    // Time for the server to see the connection close while the run is still held.
    tokio::time::sleep(Duration::from_millis(200)).await;
    drop(lock);

    let deadline = Instant::now() + Duration::from_secs(10);
    while server.number(UNITS) < 2 {
        assert!(
            Instant::now() < deadline,
            "the run was cancelled with its request"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_request_with_an_origin_is_403() {
    let server = TestServer::start_nightly().await;
    server.backlog(NIGHT_HOME).await;
    for path in NIGHT_PATHS {
        for origin in ["https://evil.example", "null"] {
            let request = server.operator(path).header("Origin", origin);
            let answer = request.send().await.unwrap();
            assert_eq!(answer.status(), 403, "{path} {origin}");
        }
    }
    assert_eq!(server.number(LAST_RUNS), 0);
    assert_eq!(server.number(UNITS), 1, "the backlog's own");
}

/// #1396: every path of the operator listener asks for the key that lies beside the store.
#[tokio::test(flavor = "multi_thread")]
async fn a_caller_without_the_stores_key_is_refused() {
    let server = TestServer::start_nightly().await;
    server.backlog(NIGHT_HOME).await;
    for path in NIGHT_PATHS {
        let none = server.operator_bare(path).send().await.unwrap();
        assert_eq!(none.status(), 401, "{path}: no key");
        let other = server.operator_bare(path).bearer_auth("0".repeat(64));
        assert_eq!(
            other.send().await.unwrap().status(),
            401,
            "{path}: another key"
        );
        let machine = server.operator_bare(path).bearer_auth(token("laptop"));
        assert_eq!(
            machine.send().await.unwrap().status(),
            401,
            "{path}: a machine's token"
        );
        // The origin is refused first, key or not.
        let origin = server.operator(path).header("Origin", "null");
        assert_eq!(origin.send().await.unwrap().status(), 403, "{path}");
    }
    assert_eq!(server.number(LAST_RUNS), 0);
    assert_eq!(server.number(UNITS), 1, "the backlog's own");
}

/// #1396: the key is a file of the server's user alone, new at each start, and stored nowhere
/// else.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn the_key_is_the_servers_alone() {
    use std::os::unix::fs::PermissionsExt;

    let mut server = TestServer::start_nightly().await;
    let path = memory_engine::operator_key_path(&server.db()).unwrap();
    let mode = std::fs::metadata(&path).unwrap().permissions().mode();
    assert_eq!(mode & 0o777, 0o600);
    let first = server.operator_key();
    assert_eq!(first.len(), 64);
    assert!(first.bytes().all(|b| b.is_ascii_hexdigit()));
    let kept: i64 = rusqlite::Connection::open(server.db())
        .unwrap()
        .query_row(
            "SELECT COUNT(*) FROM config WHERE instr(value, ?1) > 0",
            [&first],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(kept, 0, "the key is in no stored value");

    // A link left at the path is replaced, and what it pointed at is not written.
    server.stop().await;
    let elsewhere = server.db().with_file_name("elsewhere");
    std::fs::write(&elsewhere, "untouched").unwrap();
    std::fs::remove_file(&path).unwrap();
    std::os::unix::fs::symlink(&elsewhere, &path).unwrap();
    server.restart().await;
    assert_eq!(std::fs::read_to_string(&elsewhere).unwrap(), "untouched");
    assert!(
        !std::fs::symlink_metadata(&path)
            .unwrap()
            .file_type()
            .is_symlink()
    );
    let second = server.operator_key();
    assert_ne!(second, first, "a new key at each start");
    let old = server.operator_bare("/nightly/dry-run").bearer_auth(&first);
    assert_eq!(old.send().await.unwrap().status(), 401);
    let answer = server.operator("/nightly/dry-run").send().await.unwrap();
    assert_eq!(answer.status(), 200);
}

/// #1396: the owner decides a held proposal by its address, and every answer says which case
/// it is: done, no such proposal, refused with its sentence, no key.
#[tokio::test(flavor = "multi_thread")]
async fn a_decision_is_asked_by_its_address() {
    let server = TestServer::start_nightly().await;
    for text in ["the port is 8080", "The  port is\n8080"] {
        let captured = json!({ "capture": "final_message" });
        server.seed(Some(NIGHT_HOME), text, captured).await;
    }
    server.backlog(NIGHT_HOME).await;
    let answer = server.operator("/nightly/run").send().await.unwrap();
    let report: RunReport = answer.json().await.unwrap();
    let unit = report
        .units
        .iter()
        .find(|unit| !unit.record.held.is_empty())
        .expect("the two copies give a held retirement");
    let id = unit.id.unwrap();
    // The unit may hold a promotion beside it: the retirement's own position.
    let at = unit
        .record
        .held
        .iter()
        .position(|held| matches!(held.delta, memory_engine::CycleDelta::Supersede { .. }))
        .expect("a retirement among the held proposals");
    let listener = &server;
    let ask = |path: String| async move {
        let answer = listener.operator(&path).send().await.unwrap();
        (answer.status().as_u16(), answer.text().await.unwrap())
    };

    for none in [
        format!("/nightly/apply/{id}/7"),
        format!("/nightly/apply/{}/0", id + 100),
        format!("/nightly/approve/{id}/{at}"),
    ] {
        assert_eq!(ask(none.clone()).await.0, 404, "{none}");
    }
    assert_eq!(ask("/nightly/apply/x/0".into()).await.0, 400);
    let bare = server.operator_bare(&format!("/nightly/apply/{id}/{at}"));
    assert_eq!(bare.send().await.unwrap().status(), 401);
    assert_eq!(server.number("SELECT COUNT(*) FROM nightly_decisions"), 0);

    let (status, body) = ask(format!("/nightly/apply/{id}/{at}")).await;
    assert_eq!(status, 200, "{body}");
    let decision: memory_engine::types::nightly::Decision = serde_json::from_str(&body).unwrap();
    assert_eq!(
        (decision.unit, decision.position, decision.state()),
        (id, at, "applied")
    );
    assert_eq!(
        server.number("SELECT COUNT(*) FROM facts WHERE t_expired IS NOT NULL"),
        1
    );

    let again = ask(format!("/nightly/reject/{id}/{at}")).await;
    assert_eq!(again, (409, "the proposal is already applied".to_owned()));
    let (status, body) = ask(format!("/nightly/revert/{id}/{at}")).await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(
        server.number("SELECT COUNT(*) FROM facts WHERE t_expired IS NOT NULL"),
        0
    );
    let closed = ask(format!("/nightly/revert/{id}/{at}")).await;
    assert_eq!(
        closed,
        (409, "the proposal is reverted, not applied".to_owned())
    );
}
