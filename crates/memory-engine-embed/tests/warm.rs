//! The warmed connection (#1180): a recall's embed rarely pays for connection setup.
//!
//! A raw HTTP/1.1 server stands in for the embedder because wiremock cannot delay an accepted
//! connection. Every new connection waits `SETUP` before its first request is read, as DNS, TCP and
//! TLS do against a distant host; an open connection answers at once. The provider's blocking
//! client owns a runtime: every call runs in `spawn_blocking`.
#![allow(clippy::unwrap_used)] // test code: panic-on-unwrap is the intended failure signal (#725)

use std::net::SocketAddr;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use memory_engine::traits::EmbeddingProvider;
use memory_engine_embed::HttpEmbeddingProvider;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::Notify;

/// What a new connection costs here; a recall embedded in less than this reused one.
const SETUP: Duration = Duration::from_millis(300);
/// The warm-up's period in these tests: a request gets one tick, so it must exceed `SETUP`.
const TICK: Duration = Duration::from_millis(500);

const ANSWER: &str = r#"{"data":[{"index":0,"embedding":[1.0,0.0,0.0,0.0]}]}"#;

struct Embedder {
    addr: SocketAddr,
    /// Connections accepted so far.
    accepted: Arc<AtomicUsize>,
    /// Every open connection closes when notified.
    close_all: Arc<Notify>,
    /// The head of every request received, lowercased.
    requests: Arc<Mutex<Vec<String>>>,
}

impl Embedder {
    fn count(&self, method: &str) -> usize {
        let line = format!("{method} ");
        let requests = self.requests.lock().unwrap();
        requests.iter().filter(|r| r.starts_with(&line)).count()
    }
}

/// A server that closes a connection idle for more than `idle`, when given.
async fn embedder(idle: Option<Duration>) -> Embedder {
    server(idle, false).await
}

/// A server that reads every `HEAD` and never answers it.
async fn silent_on_head() -> Embedder {
    server(None, true).await
}

async fn server(idle: Option<Duration>, hang_head: bool) -> Embedder {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let accepted = Arc::new(AtomicUsize::new(0));
    let close_all = Arc::new(Notify::new());
    let requests = Arc::new(Mutex::new(Vec::new()));
    let (count, closing, log) = (
        Arc::clone(&accepted),
        Arc::clone(&close_all),
        Arc::clone(&requests),
    );
    tokio::spawn(async move {
        loop {
            let (stream, _) = listener.accept().await.unwrap();
            count.fetch_add(1, Ordering::SeqCst);
            let (closing, log) = (Arc::clone(&closing), Arc::clone(&log));
            tokio::spawn(async move {
                tokio::select! {
                    () = serve(stream, idle, hang_head, log) => {}
                    () = closing.notified() => {}
                }
            });
        }
    });
    Embedder {
        addr,
        accepted,
        close_all,
        requests,
    }
}

async fn serve(
    mut stream: TcpStream,
    idle: Option<Duration>,
    hang_head: bool,
    log: Arc<Mutex<Vec<String>>>,
) {
    tokio::time::sleep(SETUP).await;
    let mut buf = Vec::new();
    loop {
        // One request per round: the head, then `content-length` bytes of body.
        let head_end = loop {
            if let Some(i) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                break i + 4;
            }
            let mut chunk = [0_u8; 4096];
            let read = stream.read(&mut chunk);
            let n = match idle {
                Some(limit) => match tokio::time::timeout(limit, read).await {
                    Ok(n) => n.unwrap(),
                    Err(_) => return,
                },
                None => read.await.unwrap(),
            };
            if n == 0 {
                return;
            }
            buf.extend_from_slice(&chunk[..n]);
        };
        let head = String::from_utf8_lossy(&buf[..head_end]).to_ascii_lowercase();
        let length: usize = head
            .lines()
            .find_map(|l| l.strip_prefix("content-length:"))
            .map_or(0, |v| v.trim().parse().unwrap());
        while buf.len() < head_end + length {
            let mut chunk = [0_u8; 4096];
            let n = stream.read(&mut chunk).await.unwrap();
            if n == 0 {
                return;
            }
            buf.extend_from_slice(&chunk[..n]);
        }
        buf.drain(..head_end + length);
        log.lock().unwrap().push(head.clone());
        if hang_head && head.starts_with("head ") {
            std::future::pending::<()>().await;
        }
        let reply = if head.starts_with("head ") {
            "HTTP/1.1 404 Not Found\r\ncontent-length: 0\r\n\r\n".to_owned()
        } else {
            format!(
                "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\n\r\n{ANSWER}",
                ANSWER.len()
            )
        };
        stream.write_all(reply.as_bytes()).await.unwrap();
    }
}

/// The blocking client owns a runtime, which must neither start nor stop on the test's executor.
async fn provider(server: &Embedder, warm: bool) -> Arc<HttpEmbeddingProvider> {
    let url = format!("http://{}/v1/embeddings", server.addr);
    tokio::task::spawn_blocking(move || {
        let p = HttpEmbeddingProvider::new(url, "m".into(), "tei".into(), None, 4, 30).unwrap();
        Arc::new(if warm {
            p.with_warm_connections(TICK).unwrap()
        } else {
            p
        })
    })
    .await
    .unwrap()
}

/// A provider over `servers` (the first is the primary), warmed every `TICK`, holding `api_key`; each
/// URL carries a query credential.
async fn warmed_list(servers: &[&Embedder], api_key: Option<&str>) -> Arc<HttpEmbeddingProvider> {
    let mut urls = servers
        .iter()
        .map(|s| format!("http://{}/v1/embeddings?token=hunter2", s.addr));
    let first = urls.next().unwrap();
    let rest: Vec<String> = urls.collect();
    let api_key = api_key.map(str::to_owned);
    tokio::task::spawn_blocking(move || {
        let p = HttpEmbeddingProvider::new(first, "m".into(), "tei".into(), api_key, 4, 30)
            .unwrap()
            .with_fallbacks(rest)
            .unwrap();
        Arc::new(p.with_warm_connections(TICK).unwrap())
    })
    .await
    .unwrap()
}

async fn finish(provider: Arc<HttpEmbeddingProvider>) {
    tokio::task::spawn_blocking(move || drop(provider))
        .await
        .unwrap();
}

/// How long one query embed takes, once it has succeeded.
async fn recall(provider: &Arc<HttpEmbeddingProvider>) -> Duration {
    let provider = Arc::clone(provider);
    tokio::task::spawn_blocking(move || {
        let start = Instant::now();
        provider.embed_query("the lock file").unwrap();
        start.elapsed()
    })
    .await
    .unwrap()
}

#[tokio::test]
async fn a_cold_provider_pays_for_its_connection() {
    // The control: the fake bites, so the tests below prove something.
    let server = embedder(None).await;
    let provider = provider(&server, false).await;
    assert!(recall(&provider).await >= SETUP);
    assert!(recall(&provider).await < SETUP);
    finish(provider).await;
}

#[tokio::test]
async fn the_first_recall_after_start_reuses_the_warmed_connection() {
    let server = embedder(None).await;
    let provider = provider(&server, true).await;
    tokio::time::sleep(SETUP * 2).await;
    assert!(recall(&provider).await < SETUP);
    assert_eq!(server.accepted.load(Ordering::SeqCst), 1);
    finish(provider).await;
}

#[tokio::test]
async fn the_connection_outlives_a_gap_the_server_would_idle_it_out_in() {
    let server = embedder(Some(TICK * 2)).await;
    let provider = provider(&server, true).await;
    tokio::time::sleep(TICK * 6).await;
    assert!(recall(&provider).await < SETUP);
    assert_eq!(server.accepted.load(Ordering::SeqCst), 1);
    finish(provider).await;
}

#[tokio::test]
async fn a_connection_the_server_closes_is_reopened_before_the_next_recall() {
    let server = embedder(None).await;
    let provider = provider(&server, true).await;
    tokio::time::sleep(SETUP * 2).await;
    server.close_all.notify_waiters();
    tokio::time::sleep(SETUP + TICK * 2).await;
    assert!(recall(&provider).await < SETUP);
    assert_eq!(server.accepted.load(Ordering::SeqCst), 2);
    finish(provider).await;
}

#[tokio::test]
async fn every_url_is_warmed_by_a_head_that_carries_no_credential_and_touches_no_health() {
    let (a, b) = (embedder(None).await, embedder(None).await);
    let provider = warmed_list(&[&a, &b], Some("secret")).await;
    tokio::time::sleep(SETUP + TICK * 2).await;
    for server in [&a, &b] {
        assert!(server.count("head") >= 2);
        for request in server.requests.lock().unwrap().iter() {
            assert!(!request.contains("authorization"), "{request}");
            assert!(!request.contains("hunter2"), "{request}");
        }
    }
    // A HEAD answered 404 would take the primary out of the lead if it counted as a failure.
    assert!(recall(&provider).await < SETUP);
    assert_eq!((a.count("post"), b.count("post")), (1, 0));
    finish(provider).await;
}

#[tokio::test]
async fn a_url_that_never_answers_does_not_hold_up_the_others() {
    let (silent, answering) = (silent_on_head().await, embedder(None).await);
    let provider = warmed_list(&[&silent, &answering], None).await;
    tokio::time::sleep(TICK * 6).await;
    // Warmed in turn, the second URL would see a HEAD per three ticks, not one per tick.
    assert!(answering.count("head") >= 4, "{}", answering.count("head"));
    finish(provider).await;
}

#[test]
fn a_zero_interval_is_refused() {
    let provider = HttpEmbeddingProvider::new(
        "http://127.0.0.1:9/v1/embeddings".into(),
        "m".into(),
        "tei".into(),
        None,
        4,
        30,
    )
    .unwrap();
    assert!(provider.with_warm_connections(Duration::ZERO).is_err());
}

#[tokio::test]
async fn warming_again_stops_the_first_warm_up() {
    let server = embedder(None).await;
    let url = format!("http://{}/v1/embeddings", server.addr);
    let provider = tokio::task::spawn_blocking(move || {
        let p = HttpEmbeddingProvider::new(url, "m".into(), "tei".into(), None, 4, 30).unwrap();
        let p = p.with_warm_connections(TICK).unwrap();
        Arc::new(p.with_warm_connections(Duration::from_secs(60)).unwrap())
    })
    .await
    .unwrap();
    tokio::time::sleep(TICK * 6).await;
    // One HEAD from each call's first tick; the first call's thread would add one per `TICK`.
    assert!(server.count("head") <= 3, "{}", server.count("head"));
    finish(provider).await;
}
