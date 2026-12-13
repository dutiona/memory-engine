//! `HttpEmbeddingProvider` over an ordered URL list (#1182): order, failover for every failure
//! class, recovery, the all-fail error, whole calls, and the one-URL path unchanged.
//!
//! Two wiremock servers answer a distinct vector each, so an assertion names who served. A
//! closed port is a refusal. The provider's blocking client owns a runtime: every call runs in
//! `spawn_blocking`.
#![allow(clippy::unwrap_used)] // test code: panic-on-unwrap is the intended failure signal (#725)

mod common;

use std::net::TcpListener;
use std::time::Duration;

use memory_engine::ServedArtifact;
use memory_engine::error::{EmbedderError, MemoryError};
use memory_engine::traits::EmbeddingProvider;
use memory_engine_embed::HttpEmbeddingProvider;
use serde_json::{Value, json};
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, Request, ResponseTemplate};

const A: [f32; 4] = [1.0, 0.0, 0.0, 0.0];
const B: [f32; 4] = [0.0, 1.0, 0.0, 0.0];

fn vector_body(v: [f32; 4]) -> Value {
    json!({ "data": [{ "index": 0, "embedding": v }] })
}

async fn answering(v: [f32; 4]) -> MockServer {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/embeddings"))
        .respond_with(ResponseTemplate::new(200).set_body_json(vector_body(v)))
        .mount(&server)
        .await;
    server
}

async fn answering_status(status: u16) -> MockServer {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/embeddings"))
        .respond_with(ResponseTemplate::new(status).set_body_string("no"))
        .mount(&server)
        .await;
    server
}

fn closed_port_uri() -> String {
    format!("http://127.0.0.1:{}", common::closed_port())
}

fn endpoint(uri: &str) -> String {
    format!("{uri}/v1/embeddings")
}

/// A provider over `uris` in order (the first is the primary), `timeout` seconds per request.
fn list(uris: &[String], timeout: u64) -> HttpEmbeddingProvider {
    list_as(uris, timeout, "tei")
}

fn list_as(uris: &[String], timeout: u64, provider: &str) -> HttpEmbeddingProvider {
    let mut endpoints = uris.iter().map(|u| endpoint(u));
    let first = endpoints.next().unwrap();
    HttpEmbeddingProvider::new(first, "m".into(), provider.into(), None, 4, timeout)
        .unwrap()
        .with_fallbacks(endpoints.collect())
        .unwrap()
}

async fn blocking<T: Send + 'static>(f: impl FnOnce() -> T + Send + 'static) -> T {
    tokio::task::spawn_blocking(f).await.unwrap()
}

async fn hits(server: &MockServer) -> usize {
    server.received_requests().await.unwrap().len()
}

const fn kind(err: &MemoryError) -> &'static str {
    match err {
        MemoryError::Embedder(EmbedderError::Unreachable(_)) => "unreachable",
        MemoryError::Embedder(EmbedderError::KeyRejected(_)) => "key rejected",
        MemoryError::Embedder(EmbedderError::InputRejected(_)) => "input rejected",
        MemoryError::Embedder(EmbedderError::NoAnswer(_)) => "no answer",
        MemoryError::Embedder(EmbedderError::Failed(_)) => "failed",
        _ => "not an embedder error",
    }
}

#[tokio::test]
async fn the_first_url_serves_while_it_answers() {
    let (a, b) = (answering(A).await, answering(B).await);
    let uris = [a.uri(), b.uri()];
    let vectors = blocking(move || {
        let provider = list(&uris, 5);
        (0..3)
            .map(|_| provider.embed("x").unwrap())
            .collect::<Vec<_>>()
    })
    .await;
    assert!(vectors.iter().all(|v| *v == A), "{vectors:?}");
    assert_eq!((hits(&a).await, hits(&b).await), (3, 0));
}

#[tokio::test]
async fn each_failure_moves_to_the_next_url() {
    // A refusal, a gateway's 5xx, any other non-2xx, a rejected key, a slow answer and two
    // 2xx answers with no usable vector.
    enum First {
        Refused,
        Status(u16),
        Slow,
        Body(Value),
        Text(&'static str),
    }
    let cases = [
        First::Refused,
        First::Status(500),
        First::Status(502),
        First::Status(503),
        First::Status(404),
        First::Status(429),
        First::Status(401),
        First::Status(403),
        First::Slow,
        First::Body(json!({ "data": [{ "index": 0, "embedding": [1.0, 0.0, 0.0] }] })),
        First::Text("not json"),
    ];
    for case in cases {
        let b = answering(B).await;
        let first = MockServer::start().await;
        let uri = match &case {
            First::Refused => closed_port_uri(),
            First::Status(code) => {
                Mock::given(method("POST"))
                    .respond_with(ResponseTemplate::new(*code))
                    .mount(&first)
                    .await;
                first.uri()
            }
            First::Slow => {
                Mock::given(method("POST"))
                    .respond_with(
                        ResponseTemplate::new(200)
                            .set_body_json(vector_body(A))
                            .set_delay(Duration::from_secs(3)),
                    )
                    .mount(&first)
                    .await;
                first.uri()
            }
            First::Body(body) => {
                Mock::given(method("POST"))
                    .respond_with(ResponseTemplate::new(200).set_body_json(body))
                    .mount(&first)
                    .await;
                first.uri()
            }
            First::Text(text) => {
                Mock::given(method("POST"))
                    .respond_with(ResponseTemplate::new(200).set_body_string(*text))
                    .mount(&first)
                    .await;
                first.uri()
            }
        };
        let uris = [uri, b.uri()];
        let timeout = if matches!(case, First::Slow) { 1 } else { 5 };
        let vector = blocking(move || list(&uris, timeout).embed("x").unwrap()).await;
        assert_eq!(vector, B, "the next URL serves");
        assert_eq!(hits(&b).await, 1);
    }
}

#[tokio::test]
async fn an_input_rejection_ends_the_call_at_that_url() {
    for status in [400, 413, 422] {
        let (a, b) = (answering_status(status).await, answering(B).await);
        let uris = [a.uri(), b.uri()];
        let kinds = blocking(move || {
            let provider = list(&uris, 5);
            [provider.embed("x"), provider.embed("x")].map(|r| kind(&r.unwrap_err()))
        })
        .await;
        assert_eq!(kinds, ["input rejected"; 2], "status {status}");
        assert_eq!(hits(&b).await, 0, "the input is at fault, not the URL");
        assert_eq!(hits(&a).await, 2, "and the first URL is not cooled");
    }
}

/// A server that answers 503 once, then `then`.
async fn failing_once_then(then: ResponseTemplate) -> MockServer {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(503))
        .up_to_n_times(1)
        .with_priority(1)
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .respond_with(then)
        .with_priority(5)
        .mount(&server)
        .await;
    server
}

#[tokio::test]
async fn a_failed_url_is_retried_after_its_cooldown_and_leads_again() {
    let a = failing_once_then(ResponseTemplate::new(200).set_body_json(vector_body(A))).await;
    let b = answering(B).await;
    let uris = [a.uri(), b.uri()];
    let vectors = blocking(move || {
        let provider = list(&uris, 5);
        let first = provider.embed("x").unwrap();
        let second = provider.embed("x").unwrap(); // at once: the first URL is cooling
        std::thread::sleep(Duration::from_millis(1100));
        let third = provider.embed("x").unwrap(); // its trial
        let fourth = provider.embed("x").unwrap();
        [first, second, third, fourth]
    })
    .await;
    assert_eq!(vectors, [B, B, A, A]);
    assert_eq!(hits(&a).await, 3, "one failure, the trial, then it leads");
    assert_eq!(hits(&b).await, 2);
}

#[tokio::test]
async fn a_trial_answered_with_an_input_rejection_leaves_the_url_up() {
    let a = failing_once_then(ResponseTemplate::new(400)).await;
    let b = answering(B).await;
    let uris = [a.uri(), b.uri()];
    let kinds = blocking(move || {
        let provider = list(&uris, 5);
        assert_eq!(provider.embed("x").unwrap(), B);
        std::thread::sleep(Duration::from_millis(1100));
        // The trial gets a 400: the URL answered, so it is up and leads the next call.
        let trial = kind(&provider.embed("x").unwrap_err());
        let next = kind(&provider.embed("x").unwrap_err());
        [trial, next]
    })
    .await;
    assert_eq!(kinds, ["input rejected"; 2]);
    assert_eq!(hits(&a).await, 3);
    assert_eq!(hits(&b).await, 1);
}

#[tokio::test]
async fn every_url_failing_returns_the_error_that_asks_most_of_a_retry() {
    let slow = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(200).set_delay(Duration::from_secs(3)))
        .mount(&slow)
        .await;
    let (s503, s401) = (answering_status(503).await, answering_status(401).await);
    let cases: [([String; 2], &str); 4] = [
        ([closed_port_uri(), closed_port_uri()], "unreachable"),
        ([s503.uri(), closed_port_uri()], "failed"),
        ([closed_port_uri(), s401.uri()], "key rejected"),
        ([slow.uri(), closed_port_uri()], "no answer"),
    ];
    for (uris, expected) in cases {
        let err = blocking(move || list(&uris, 1).embed("x").unwrap_err()).await;
        assert_eq!(kind(&err), expected, "{err}");
    }
}

fn nines(_: &str) -> Vec<f32> {
    vec![9.0; 4]
}

fn words(text: &str) -> usize {
    text.split_whitespace().count() + 1
}

fn letters(text: &str) -> Vec<f32> {
    let n = |w: &str| {
        let n = text.split_whitespace().filter(|x| *x == w).count();
        f32::from(u16::try_from(n).unwrap())
    };
    vec![n("a"), n("b"), n("c"), 1.0]
}

fn inputs(request: &Request) -> Vec<String> {
    let body: Value = serde_json::from_slice(&request.body).unwrap();
    match &body["input"] {
        Value::String(s) => vec![s.clone()],
        Value::Array(a) => a.iter().map(|v| v.as_str().unwrap().to_owned()).collect(),
        other => panic!("no input in {other}"),
    }
}

async fn mount_tokenize(server: &MockServer) {
    Mock::given(method("POST"))
        .and(path("/tokenize"))
        .respond_with(|request: &Request| {
            let body: Value = serde_json::from_slice(&request.body).unwrap();
            let n = words(body["content"].as_str().unwrap());
            ResponseTemplate::new(200).set_body_json(json!({ "tokens": vec![0; n] }))
        })
        .mount(server)
        .await;
}

/// An embedder answering `vector` of each input, `n_ok` times, then 503 (`None`: always).
async fn mount_embed(server: &MockServer, vector: fn(&str) -> Vec<f32>, n_ok: Option<u64>) {
    let mut ok = Mock::given(method("POST"))
        .and(path("/v1/embeddings"))
        .respond_with(move |request: &Request| {
            let data: Vec<Value> = inputs(request)
                .iter()
                .enumerate()
                .map(|(i, t)| json!({ "index": i, "embedding": vector(t) }))
                .collect();
            ResponseTemplate::new(200).set_body_json(json!({ "data": data }))
        })
        .with_priority(1);
    if let Some(n) = n_ok {
        ok = ok.up_to_n_times(n);
        Mock::given(method("POST"))
            .and(path("/v1/embeddings"))
            .respond_with(ResponseTemplate::new(503))
            .with_priority(5)
            .mount(server)
            .await;
    }
    ok.mount(server).await;
}

fn limited(uris: &[String], limit: usize) -> HttpEmbeddingProvider {
    // llama.cpp counts at the server's /tokenize.
    list_as(uris, 5, "llama.cpp").with_served_artifact(ServedArtifact {
        artifact_sha256: "0".repeat(64),
        pooling: "last".into(),
        normalization: "l2".into(),
        max_input_tokens: limit,
    })
}

#[tokio::test]
async fn a_chunked_text_is_embedded_whole_at_one_url() {
    // The first URL counts the text and embeds one piece, then answers 503: the whole call
    // restarts at the second, which counts and embeds every piece itself.
    let (a, b) = (MockServer::start().await, MockServer::start().await);
    for server in [&a, &b] {
        mount_tokenize(server).await;
    }
    mount_embed(&a, nines, Some(1)).await;
    mount_embed(&b, letters, None).await;
    let text = [["a"; 7], ["b"; 7], ["c"; 7]].concat().join(" ");
    let uris = [a.uri(), b.uri()];
    let sent_text = text.clone();
    let vector = blocking(move || {
        let mut provider = limited(&uris, 8);
        provider = provider.with_query_instruction("");
        provider.embed(&sent_text).unwrap()
    })
    .await;
    let at_b: Vec<String> = b
        .received_requests()
        .await
        .unwrap()
        .iter()
        .filter(|r| r.url.path() == "/v1/embeddings")
        .flat_map(inputs)
        .collect();
    assert_eq!(
        at_b.concat(),
        text,
        "every piece reached the second URL: {at_b:?}"
    );
    assert_eq!(at_b.len(), 3);
    // The pooled vector is the second URL's own (the mean of its pieces' vectors weighted by
    // their counts, L2-normalised): the first URL's nines never mix in.
    let mut sum = [0.0_f64; 4];
    for piece in &at_b {
        let weight = f64::from(u32::try_from(words(piece)).unwrap());
        for (s, x) in sum.iter_mut().zip(letters(piece)) {
            *s = weight.mul_add(f64::from(x), *s);
        }
    }
    let norm = sum.iter().map(|x| x * x).sum::<f64>().sqrt();
    for (got, want) in vector.iter().zip(sum) {
        assert!((f64::from(*got) - want / norm).abs() < 1e-5, "{vector:?}");
    }
}

#[tokio::test]
async fn a_batch_fails_over_whole() {
    let (a, b) = (answering_status(503).await, MockServer::start().await);
    mount_embed(&b, letters, None).await;
    let uris = [a.uri(), b.uri()];
    let vectors = blocking(move || list(&uris, 5).embed_batch(&["a b", "c"]).unwrap()).await;
    assert_eq!(
        vectors,
        vec![vec![1.0, 1.0, 0.0, 1.0], vec![0.0, 0.0, 1.0, 1.0]]
    );
    assert_eq!(hits(&a).await, 1);
    assert_eq!(hits(&b).await, 1, "one request for the whole batch");
}

#[tokio::test]
async fn one_url_behaves_as_before() {
    let a = answering_status(503).await;
    let uri = a.uri();
    let texts = blocking(move || {
        let plain =
            HttpEmbeddingProvider::new(endpoint(&uri), "m".into(), "tei".into(), None, 4, 5)
                .unwrap();
        let listed =
            HttpEmbeddingProvider::new(endpoint(&uri), "m".into(), "tei".into(), None, 4, 5)
                .unwrap()
                .with_fallbacks(vec![])
                .unwrap();
        [&plain, &listed].map(|p| {
            // Two failing calls both reach the URL: nothing is cooled, nothing is skipped.
            let first = p.embed("x").unwrap_err().to_string();
            let second = p.embed("x").unwrap_err().to_string();
            assert_eq!(first, second);
            first
        })
    })
    .await;
    assert_eq!(texts[0], texts[1], "the same error text");
    assert!(!texts[1].contains("every embedder"), "{}", texts[1]);
    assert_eq!(hits(&a).await, 4);
}

#[tokio::test]
async fn a_query_embed_ends_at_its_deadline_on_every_url() {
    // Both servers answer after 3 s, well past the 300 ms deadline, and the client timeout is
    // 30 s: only the deadline can end the call, and a call that ends before 3 s did.
    let slow = |v: [f32; 4]| async move {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/v1/embeddings"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_json(vector_body(v))
                    .set_delay(Duration::from_secs(3)),
            )
            .mount(&server)
            .await;
        server
    };
    let (a, b) = (slow(A).await, slow(B).await);
    let uris = [a.uri(), b.uri()];
    let start = std::time::Instant::now();
    let err = blocking(move || {
        let provider = list(&uris, 30);
        provider
            .embed_query_until("q", std::time::Instant::now() + Duration::from_millis(300))
            .unwrap_err()
    })
    .await;
    assert!(
        matches!(err, MemoryError::Embedder(EmbedderError::NoAnswer(_))),
        "{err}"
    );
    assert!(
        start.elapsed() < Duration::from_secs(2),
        "{:?}",
        start.elapsed()
    );
    assert_eq!(hits(&b).await, 0, "the deadline stopped the list");
}

#[tokio::test]
async fn a_bad_url_list_is_refused_by_position() {
    let sentinel = format!("url-secret-{}", std::process::id());
    let keyed = format!("http://gateway.example/v1/embeddings?key={sentinel}");
    // (primary, fallbacks, what the refusal says)
    let cases: [(&str, Vec<String>, &str); 5] = [
        (
            &keyed,
            vec![format!("ftp://gateway.example/e?key={sentinel}")],
            "URL 2 is not",
        ),
        (&keyed, vec![String::new()], "URL 2 is not"),
        ("not a url", vec![keyed.clone()], "URL 1 is not"),
        (&keyed, vec![keyed.clone()], "URLs 1 and 2 are the same"),
        // A one-entry list is validated too.
        ("ftp://gateway.example/e", vec![], "URL 1 is not"),
    ];
    for (primary, fallbacks, says) in cases {
        let primary = primary.to_owned();
        let err = blocking(move || {
            HttpEmbeddingProvider::new(primary, "m".into(), "tei".into(), None, 4, 5)
                .unwrap()
                .with_fallbacks(fallbacks)
                .err()
                .expect("refused")
        })
        .await;
        let text = err.to_string();
        assert!(text.contains(says), "{text}");
        assert!(!text.contains(&sentinel), "{text}");
    }
}

/// A listener that never accepts: TCP connects into its backlog and a TLS handshake never
/// completes, a deterministic black hole with no SYN dropping and no external address.
fn silent_https_uri() -> (TcpListener, String) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let uri = format!(
        "https://127.0.0.1:{}",
        listener.local_addr().unwrap().port()
    );
    (listener, uri)
}

#[tokio::test]
async fn the_connect_bound_fails_over_a_silent_url_fast() {
    let (_held, silent) = silent_https_uri();
    let b = answering(B).await;
    let uris = [silent, b.uri()];
    let start = std::time::Instant::now();
    // `timeout_secs` 10: without a connect bound the first URL would hold the call 10 s.
    let vector = blocking(move || list(&uris, 10).embed("x").unwrap()).await;
    assert_eq!(vector, B);
    assert!(
        start.elapsed() < Duration::from_secs(2),
        "{:?}",
        start.elapsed()
    );
}

#[tokio::test]
async fn the_connect_bound_is_off_for_a_single_url() {
    let (_held, silent) = silent_https_uri();
    let start = std::time::Instant::now();
    let err = blocking(move || {
        HttpEmbeddingProvider::new(endpoint(&silent), "m".into(), "tei".into(), None, 4, 2)
            .unwrap()
            .embed("x")
            .unwrap_err()
    })
    .await;
    assert_eq!(kind(&err), "no answer", "{err}");
    assert!(
        start.elapsed() >= Duration::from_secs(2),
        "{:?}",
        start.elapsed()
    );
}

#[tokio::test]
async fn an_empty_batch_sends_nothing_and_changes_no_health() {
    // The first URL fails once (1 s cooldown) and keeps failing, and is due again after 1.1 s. An empty
    // batch sends nothing, so it must not claim that trial and record the URL as answering: the failed
    // trial that follows has to double the cooldown to 2 s.
    let a = answering_status(503).await;
    let b = answering(B).await;
    let uris = [a.uri(), b.uri()];
    blocking(move || {
        let provider = list(&uris, 5);
        assert_eq!(provider.embed("x").unwrap(), B); // the first URL fails: failures 1, due in 1 s
        std::thread::sleep(Duration::from_millis(1100));
        assert_eq!(provider.embed_batch(&[]).unwrap(), Vec::<Vec<f32>>::new());
        assert_eq!(provider.embed("x").unwrap(), B); // the trial at the first URL fails: failures 2, due in 2 s
        std::thread::sleep(Duration::from_millis(1100));
        assert_eq!(provider.embed("x").unwrap(), B); // still cooling: the first URL is not asked
    })
    .await;
    assert_eq!(
        hits(&a).await,
        2,
        "the failure and one trial; the empty batch claimed nothing"
    );
}

#[tokio::test]
async fn with_fallbacks_sets_the_list_and_a_one_url_list_has_no_connect_bound() {
    let (_held, silent) = silent_https_uri();
    let third = [0.0, 0.0, 1.0, 0.0];
    let (a, b, c) = (
        answering_status(503).await,
        answering(B).await,
        answering(third).await,
    );
    // A second call replaces the fallbacks of the first: the list is the endpoint, then the last fallbacks. The
    // endpoint fails, so the answer says which fallback follows it.
    let (uris, ok_uri) = ([a.uri(), b.uri(), c.uri()], silent.clone());
    blocking(move || {
        let provider =
            HttpEmbeddingProvider::new(endpoint(&uris[0]), "m".into(), "tei".into(), None, 4, 5)
                .unwrap()
                .with_fallbacks(vec![endpoint(&uris[1])])
                .unwrap()
                .with_fallbacks(vec![endpoint(&uris[2])])
                .unwrap();
        assert_eq!(provider.embed("x").unwrap(), third);
        // A list reduced to one URL is today's plain request: no 250 ms connect bound.
        let single =
            HttpEmbeddingProvider::new(endpoint(&ok_uri), "m".into(), "tei".into(), None, 4, 2)
                .unwrap()
                .with_fallbacks(vec![endpoint(&uris[1])])
                .unwrap()
                .with_fallbacks(vec![])
                .unwrap();
        let start = std::time::Instant::now();
        let err = single.embed("x").unwrap_err();
        assert_eq!(kind(&err), "no answer", "{err}");
        assert!(
            start.elapsed() >= Duration::from_secs(2),
            "{:?}",
            start.elapsed()
        );
    })
    .await;
    assert_eq!(hits(&a).await, 1);
    assert_eq!(hits(&b).await, 0, "the replaced fallback is never asked");
    assert_eq!(hits(&c).await, 1);
}
