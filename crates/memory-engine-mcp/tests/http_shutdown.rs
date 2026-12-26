//! A stop drains the tool calls already started, stops the embedding drain, then flushes the
//! sidecar snapshot.

mod common;

use std::time::{Duration, Instant};

use common::{DIM, TestServer, fixture};
use serde_json::json;
use wiremock::matchers::{method, path};
use wiremock::{Mock, ResponseTemplate};

async fn slow_embedder(server: &TestServer, delay: Duration) {
    server.embedder.reset().await;
    Mock::given(method("POST"))
        .and(path("/v1/embeddings"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(json!({ "data": [{ "embedding": vec![0.25_f32; DIM] }] }))
                .set_delay(delay),
        )
        .mount(&server.embedder)
        .await;
}

async fn wait_for_embed_request(server: &TestServer) {
    let deadline = Instant::now() + Duration::from_secs(10);
    while server
        .embedder
        .received_requests()
        .await
        .unwrap()
        .is_empty()
    {
        assert!(
            Instant::now() < deadline,
            "the embedder never received the call"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

/// A query embed that answers just inside recall's limit, so the call stays in flight.
const SLOW_QUERY: Duration = Duration::from_millis(400);

fn recall(server: &TestServer) -> reqwest::RequestBuilder {
    server.rpc(
        Some("laptop"),
        "tools/call",
        &json!({ "name": "recall", "arguments": { "query": "in flight" } }),
    )
}

#[tokio::test(flavor = "multi_thread")]
async fn shutdown_lets_an_in_flight_call_finish() {
    let mut server = TestServer::start().await;
    slow_embedder(&server, SLOW_QUERY).await;
    let call = tokio::spawn(recall(&server).send());
    wait_for_embed_request(&server).await;

    server.stop().await;

    let response = call.await.unwrap().unwrap();
    assert_eq!(response.status(), 200);
    assert_eq!(server.records().len(), 1, "the call committed its record");
    assert!(server.snapshot_path().is_file());
    assert!(
        reqwest::Client::new()
            .get(format!("{}/mcp", server.url))
            .send()
            .await
            .is_err(),
        "the listener still accepts connections after a stop"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn shutdown_waits_for_an_abandoned_call() {
    let mut server = TestServer::start().await;
    slow_embedder(&server, SLOW_QUERY).await;
    let call = tokio::spawn(recall(&server).send());
    wait_for_embed_request(&server).await;
    // The client hangs up mid-call; rmcp keeps running the call in its own task.
    call.abort();
    let _ = call.await;

    server.stop().await;

    assert_eq!(
        server.records().len(),
        1,
        "the flush ran before the call committed"
    );
    assert!(server.snapshot_path().is_file());
}

#[tokio::test(flavor = "multi_thread")]
async fn a_drain_write_never_lands_after_the_stop() {
    let mut server = TestServer::start().await;
    slow_embedder(&server, Duration::from_secs(2)).await;
    let reply = server
        .tool("laptop", "remember", json!({ "content": "in flight" }))
        .await;
    assert!(!reply.is_error, "{reply:?}");
    let id: i64 = reply.body.split(' ').nth(1).unwrap().parse().unwrap();
    wait_for_embed_request(&server).await;

    let started = Instant::now();
    server.stop().await;
    assert!(
        started.elapsed() < Duration::from_millis(1500),
        "{:?}",
        started.elapsed()
    );
    assert!(server.snapshot_path().is_file());

    tokio::time::sleep(Duration::from_millis(2500)).await;
    assert!(server.queue(id).is_some(), "the fact still waits");
    assert!(!server.has_vector(id).await);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_stalled_connection_does_not_hold_the_shutdown() {
    use tokio::io::AsyncWriteExt;

    let mut server = TestServer::start().await;
    // A peer that starts a request and never finishes it: no token needed.
    let mut stalled = tokio::net::TcpStream::connect(server.url.trim_start_matches("http://"))
        .await
        .unwrap();
    stalled.write_all(b"POST /mcp HTTP/1.1\r\n").await.unwrap();
    tokio::time::sleep(Duration::from_millis(100)).await;

    let started = Instant::now();
    server.stop().await;

    assert!(
        started.elapsed() < Duration::from_secs(9),
        "{:?}",
        started.elapsed()
    );
    assert!(server.snapshot_path().is_file());
    drop(stalled);
}

/// #1228: a start is answered before its row is written, so a stop in between must wait for the
/// row, or every deploy would lose the log of the starts it just served.
#[tokio::test(flavor = "multi_thread")]
async fn a_stop_waits_for_the_row_of_an_answered_start() {
    let mut server = TestServer::start().await;
    let lock = rusqlite::Connection::open(server.db()).unwrap();
    lock.execute_batch("BEGIN IMMEDIATE").unwrap();
    let start = fixture("session-start-resume");
    let answer = server.read_context("laptop", &start, None).await;
    assert_eq!(answer.status, 200);
    let db = server.db();

    let release = tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(500)).await;
        lock.execute_batch("ROLLBACK").unwrap();
    });
    server.stop().await;
    release.await.unwrap();

    let rows: i64 = rusqlite::Connection::open(db)
        .unwrap()
        .query_row("SELECT COUNT(*) FROM recall_injections", [], |r| r.get(0))
        .unwrap();
    assert_eq!(rows, 1, "the stop waited for the row");
}

/// #1289: a stop waits for the night's write under way, and the run writes nothing after it.
#[tokio::test(flavor = "multi_thread")]
async fn a_night_write_never_lands_after_the_stop() {
    let mut server = TestServer::start_nightly().await;
    server.backlog("user:alice/project:night").await;
    let (lock, refused, held) = server.hold_a_run().await;
    assert_eq!(refused.status(), 409);

    let release = tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(500)).await;
        drop(lock);
    });
    server.stop().await;
    release.await.unwrap();

    // The write under way, the run's own value, landed before the stop returned.
    let kept = "SELECT COUNT(*) FROM config WHERE key = 'nightly_last_run'";
    assert_eq!(server.number(kept), 1, "the stop did not wait");
    // The run goes on, and its unit's write finds the fence closed.
    assert_eq!(held.await.unwrap().status(), 503);
    assert_eq!(
        server.number("SELECT COUNT(*) FROM nightly_units"),
        1,
        "the backlog's own alone"
    );
    let unfinished = "SELECT json_extract(value, '$.ended_at') IS NULL FROM config \
                       WHERE key = 'nightly_last_run'";
    assert_eq!(server.number(unfinished), 1);
}
