//! The warmed connection (#1180): a recall's embed never pays for connection setup.
//!
//! A raw HTTP/1.1 server stands in for the embedder because wiremock cannot delay an accepted
//! connection. Every new connection waits `SETUP` before its first request is read, as DNS, TCP and
//! TLS do against a distant host; an open connection answers at once. The provider's blocking
//! client owns a runtime: every call runs in `spawn_blocking`.
#![allow(clippy::unwrap_used)] // test code: panic-on-unwrap is the intended failure signal (#725)

use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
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
}

/// A server that closes a connection idle for more than `idle`, when given.
async fn embedder(idle: Option<Duration>) -> Embedder {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let accepted = Arc::new(AtomicUsize::new(0));
    let close_all = Arc::new(Notify::new());
    let (count, closing) = (Arc::clone(&accepted), Arc::clone(&close_all));
    tokio::spawn(async move {
        loop {
            let (stream, _) = listener.accept().await.unwrap();
            count.fetch_add(1, Ordering::SeqCst);
            let closing = Arc::clone(&closing);
            tokio::spawn(async move {
                tokio::select! {
                    () = serve(stream, idle) => {}
                    () = closing.notified() => {}
                }
            });
        }
    });
    Embedder {
        addr,
        accepted,
        close_all,
    }
}

async fn serve(mut stream: TcpStream, idle: Option<Duration>) {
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
