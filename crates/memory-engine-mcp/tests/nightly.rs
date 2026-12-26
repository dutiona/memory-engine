//! The nightly job gives way to session starts (#1289, decision 1): a start that arrives during
//! its long read is answered in time, and the run still ends with its unit.

mod common;

use std::time::Duration;

use common::{TestServer, fixture};
use memory_engine::types::Timestamp;
use memory_engine::types::nightly::NightlyTrigger;
use memory_engine_mcp::nightly::Nightly;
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
