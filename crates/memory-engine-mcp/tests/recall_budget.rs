//! What one `recall` answer may hold (ADR-0020 §8, #1245): a search cuts each memory to the passage
//! that matched, and a read by id gives one memory in full, piece by piece, under a search's
//! visibility.

mod common;

use common::{DIM, Reply, TestServer};
use memory_engine::types::{Duration, FactType, Timestamp};
use serde_json::{Value, json};

const PROJECT_KEY: &str = "github.com/example/project";
const PROJECT_HOME: &str = "user:alice/project:github.com%2Fexample%2Fproject";
const BUCKET: &str = "unscoped:laptop";

async fn recall(server: &TestServer, args: Value) -> Reply {
    server.tool("laptop", "recall", args).await
}

/// The one result of a read by id.
fn only(reply: &Reply) -> Value {
    assert!(!reply.is_error, "{reply:?}");
    let answer = reply.json();
    assert!(answer.get("search").is_none(), "a read is not a search");
    let results = answer["results"].as_array().unwrap();
    assert_eq!(results.len(), 1);
    results[0].clone()
}

#[tokio::test]
async fn a_read_refuses_what_a_search_would_not_return() {
    let server = TestServer::start().await;
    let at_root = server.seed(None, "kestrel at root", json!({})).await;
    let on_desktop = server
        .seed(Some("unscoped:desktop"), "kestrel on desktop", json!({}))
        .await;
    let in_project = server
        .seed(Some(PROJECT_HOME), "kestrel in the project", json!({}))
        .await;
    let in_bucket = server
        .seed(Some(BUCKET), "kestrel in the bucket", json!({}))
        .await;
    let forgotten = server
        .seed(Some(BUCKET), "kestrel forgotten", json!({}))
        .await;
    let ended = server.seed(Some(BUCKET), "kestrel ended", json!({})).await;
    let not_yet = server
        .seed(Some(BUCKET), "kestrel not yet valid", json!({}))
        .await;
    let forget = server
        .tool(
            "laptop",
            "forget",
            json!({ "id": forgotten, "reason": "gone" }),
        )
        .await;
    assert_eq!(forget.body, "forgotten");
    server.sql(&format!(
        "UPDATE facts SET t_invalid = '2026-01-01T00:00:00+00:00' WHERE id = {ended}; \
         UPDATE facts SET t_valid = '2999-01-01T00:00:00+00:00' WHERE id = {not_yet}"
    ));

    for id in [
        999_999, -1, at_root, on_desktop, in_project, forgotten, ended, not_yet,
    ] {
        for args in [json!({ "id": id }), json!({ "id": id, "from": 1_000_000 })] {
            let reply = recall(&server, args.clone()).await;
            assert!(!reply.is_error, "{args}: {reply:?}");
            assert_eq!(reply.body, "not found", "{args}");
            let record = server.records().pop().unwrap().1;
            assert_eq!(record["call"], reply.call);
            assert_eq!(record["fact_ids"], json!([]), "{args}");
            let from = args.get("from").cloned().unwrap_or_else(|| json!(0));
            assert_eq!(record["read"], json!({ "id": id, "from": from }));
        }
    }

    // Naming the project swaps the Home, exactly as a search does.
    let reply = recall(&server, json!({ "id": in_project, "project": PROJECT_KEY })).await;
    let read = only(&reply);
    assert_eq!(read["content"], "kestrel in the project");
    assert_eq!(read["scope"], PROJECT_KEY);
    let reply = recall(&server, json!({ "id": in_bucket, "project": PROJECT_KEY })).await;
    assert_eq!(reply.body, "not found");
    let reply = recall(&server, json!({ "id": in_bucket, "project": "nowhere" })).await;
    assert!(reply.is_error, "{reply:?}");
    assert!(reply.body.contains("unknown project: \"nowhere\""));
}

#[tokio::test]
async fn an_id_reads_the_whole_memory_in_pieces() {
    let server = TestServer::start().await;
    // " é" is 3 bytes and starts at 1 + 3k, so byte 30,000 falls inside an `é`.
    let long = format!("a{}z", " é".repeat(29_808));
    assert_eq!(long.len(), 89_426);
    assert!(!long.is_char_boundary(30_000));
    let id = server
        .seed(Some(PROJECT_HOME), &long, json!({ "machine": "desktop" }))
        .await;

    let mut args = json!({ "id": id, "project": PROJECT_KEY });
    let mut read = String::new();
    let mut calls = 0;
    loop {
        let reply = recall(&server, args).await;
        let result = only(&reply);
        let piece = result["content"].as_str().unwrap();
        let from = read.len();
        read.push_str(piece);
        calls += 1;
        assert!(piece.len() <= 30_000, "{}", piece.len());
        let part = &result["truncated"];
        assert_eq!(part["from"], from);
        assert_eq!(part["to"], read.len());
        assert_eq!(part["size"], long.len());

        let record = server.records().pop().unwrap().1;
        assert_eq!(record["fact_ids"], json!([id]));
        assert_eq!(
            record["read"],
            json!({ "id": id, "from": from, "to": read.len() })
        );
        assert_eq!(record["project_arg"], PROJECT_KEY);
        assert_eq!(record["scope"], json!([PROJECT_HOME, "user:alice"]));

        // The arguments a part names are sent as they are.
        match part.get("recall") {
            Some(next) => args = next.clone(),
            None => break,
        }
    }
    assert_eq!(calls, 3);
    assert!(read == long, "the pieces joined are the memory");

    let short = server
        .seed(
            Some("user:alice"),
            "a short one",
            json!({ "machine": "desktop" }),
        )
        .await;
    let result = only(&recall(&server, json!({ "id": short })).await);
    assert_eq!(result["content"], "a short one");
    assert_eq!(result["scope"], "user");
    assert_eq!(result["machine"], "desktop");
    assert!(result.get("truncated").is_none(), "{result}");
}

#[tokio::test]
async fn query_and_id_are_exclusive() {
    let server = TestServer::start().await;
    let id = server.seed(Some(BUCKET), "aé", json!({})).await;
    for (args, says) in [
        (json!({}), "query or id"),
        (json!({ "project": PROJECT_KEY }), "query or id"),
        (json!({ "query": "kestrel", "id": id }), "query or id"),
        (
            json!({ "query": "kestrel", "from": 0 }),
            "from goes with id",
        ),
        (json!({ "id": id, "from": -1 }), "-1"),
        (json!({ "id": id, "from": 3 }), "holds 3 bytes"),
        (json!({ "id": id, "from": 4 }), "holds 3 bytes"),
        (json!({ "id": id, "limit": 3 }), "limit"),
    ] {
        let reply = recall(&server, args.clone()).await;
        assert!(reply.is_error, "{args}: {reply:?}");
        assert!(reply.body.contains(says), "{args}: {reply:?}");
    }
    let result = only(&recall(&server, json!({ "id": id, "from": 2 })).await);
    assert_eq!(result["content"], "é", "an offset inside a character");
    assert_eq!(
        result["truncated"],
        json!({ "from": 1, "to": 3, "size": 3 })
    );
}

/// `size` bytes of words that no query here holds, with `sentence` at `at`.
fn planted(size: usize, sentence: &str, at: usize) -> String {
    let filler = "lorem ipsum dolor ".repeat(size.div_ceil(18));
    let text = format!(
        "{}. {sentence}. {}",
        &filler[..at],
        &filler[at..size - sentence.len() - 4]
    );
    assert_eq!(text.len(), size);
    text
}

/// #1245's acceptance: ten large memories make one bounded answer, each showing the passage that
/// matched. It also prints the measure the issue asks for: evidence found per 1,000 tokens.
#[tokio::test]
async fn large_memories_answer_within_the_budget() {
    let server = TestServer::start().await;
    let mut memories = std::collections::HashMap::new();
    for i in 0..10_usize {
        // `remember`'s largest memory, then nine of the size of production's largest.
        let size = if i == 0 { 1 << 20 } else { 89_426 };
        let sentence = format!("Finding {i}: the kestrel nests on ledge number {i}");
        let at = [0, size / 2, size - 100][i % 3];
        let content = planted(size, &sentence, at);
        let id = server.seed(Some(PROJECT_HOME), &content, json!({})).await;
        memories.insert(id, (sentence, content));
    }
    let reply = recall(
        &server,
        json!({ "query": "where does the kestrel nest?", "project": PROJECT_KEY }),
    )
    .await;
    assert!(!reply.is_error, "{reply:?}");
    let answer = reply.json();
    let results = answer["results"].as_array().unwrap();
    assert_eq!(results.len(), 10);
    let (mut shown, mut full) = (0, 0);
    for result in results {
        let id = result["id"].as_i64().unwrap();
        let (sentence, content) = &memories[&id];
        let text = result["content"].as_str().unwrap();
        assert!(text.len() <= 3_000, "{}", text.len());
        assert!(text.contains(sentence.as_str()), "{sentence:?}: {text}");
        let part = &result["truncated"];
        let at = |key: &str| usize::try_from(part[key].as_u64().unwrap()).unwrap();
        assert_eq!(part["size"], content.len());
        assert_eq!(&content[at("from")..at("to")], text);
        // The call the cut names, sent as it is, reads the memory from its start.
        assert_eq!(part["recall"], json!({ "id": id, "project": PROJECT_KEY }));
        let read = only(&recall(&server, part["recall"].clone()).await);
        assert_eq!(read["truncated"]["from"], 0);
        assert!(content.starts_with(read["content"].as_str().unwrap()));
        shown += text.len();
        full += content.len();
    }
    assert!(shown <= 30_000, "{shown}");
    let per_1000_tokens = |bytes: usize| 10.0 * 4_000.0 / f64::from(u32::try_from(bytes).unwrap());
    println!(
        "10 of 10 sentences, per 1,000 tokens (bytes / 4): {:.3} in the {full} bytes of the \
         memories, {:.3} in the {shown} bytes shown",
        per_1000_tokens(full),
        per_1000_tokens(shown),
    );
}

#[tokio::test]
async fn a_memory_of_3000_bytes_is_unchanged() {
    let server = TestServer::start().await;
    let whole = planted(3_000, "a kestrel", 1_500);
    let id = server
        .seed(Some(BUCKET), &whole, json!({ "machine": "laptop" }))
        .await;
    let answer = recall(&server, json!({ "query": "kestrel" })).await.json();
    let result = &answer["results"][0];
    assert_eq!(
        *result,
        json!({
            "id": id, "kind": "remembered", "scope": "unscoped", "date": result["date"],
            "machine": "laptop", "content": whole,
        })
    );

    let longer = planted(3_001, "a merlin", 1_500);
    server.seed(Some(BUCKET), &longer, json!({})).await;
    let answer = recall(&server, json!({ "query": "merlin" })).await.json();
    let cut = answer["results"]
        .as_array()
        .unwrap()
        .iter()
        .find(|r| r["truncated"].is_object())
        .expect("3,001 bytes are cut");
    assert_eq!(cut["truncated"]["size"], 3_001);
    assert_eq!(cut["content"].as_str().unwrap().len(), 3_000);
}

/// A vector further from the mock embedder's query the larger `step` is.
fn away(step: u16) -> Vec<f32> {
    let mut vector = vec![0.25; DIM];
    vector[0] = f32::from(step).mul_add(0.05, vector[0]);
    vector
}

/// A remembered memory of the bucket, `step` away from the query.
async fn seed_away(server: &TestServer, content: &str, step: u16) -> i64 {
    let kind = FactType::Semantic;
    server
        .seed_vector(Some(BUCKET), content, json!({}), kind, None, away(step))
        .await
}

/// What a `recall` of `query` shows, and its call record.
async fn searched(server: &TestServer, query: &str) -> (Vec<Value>, Value) {
    let reply = recall(server, json!({ "query": query })).await;
    assert!(!reply.is_error, "{reply:?}");
    let results = reply.json()["results"].as_array().unwrap().clone();
    (results, server.records().pop().unwrap().1)
}

fn ids(results: &[Value]) -> Vec<i64> {
    results.iter().map(|r| r["id"].as_i64().unwrap()).collect()
}

/// #1297's reproduction: twelve copies of one text took nine places of ten.
#[tokio::test]
async fn a_text_is_shown_once_beside_the_other_memories() {
    let server = TestServer::start().await;
    let copy = json!({ "content": "never tag a release on a Friday" });
    for _ in 0..12 {
        let reply = server.tool("laptop", "remember", copy.clone()).await;
        assert!(!reply.is_error, "{reply:?}");
    }
    server
        .seed(Some("user:alice"), "tag a release from main", json!({}))
        .await;
    server.wait_drained().await;
    let (results, _) = searched(&server, "tag a release").await;
    let mut texts: Vec<_> = results.iter().map(|r| r["content"].clone()).collect();
    texts.sort_by_key(ToString::to_string);
    assert_eq!(
        texts,
        ["never tag a release on a Friday", "tag a release from main"]
    );
    assert!(
        results.iter().all(|r| r.get("variants").is_none()),
        "`forget` retracts a byte-identical copy with the one it names: {results:?}"
    );
}

#[tokio::test]
async fn the_ids_to_forget_with_a_text_are_named() {
    let server = TestServer::start().await;
    let seed = async |content: &str, metadata: Value, days: i64| {
        let filed = Some(Timestamp::now() - Duration::days(days));
        let kind = FactType::Semantic;
        server
            .seed_as(Some(BUCKET), content, metadata, kind, filed)
            .await
    };
    let shown = seed("Never tag on a Friday", json!({}), 2).await;
    seed("Never tag on a Friday", json!({}), 3).await;
    let spaced = seed("never  tag on a\nFRIDAY", json!({}), 4).await;
    let captured = json!({ "capture": "final_message" });
    let newest = seed("never tag on a friday", captured, 1).await;

    let (results, _) = searched(&server, "friday").await;
    assert_eq!(ids(&results), [shown]);
    let mut variants: Vec<i64> = serde_json::from_value(results[0]["variants"].clone()).unwrap();
    variants.sort_unstable();
    assert_eq!(variants, [spaced, newest]);

    for id in [shown, spaced, newest] {
        let args = json!({ "id": id, "reason": "obsolete" });
        let reply = server.tool("laptop", "forget", args).await;
        assert_eq!(reply.body, "forgotten");
    }
    let (results, _) = searched(&server, "friday").await;
    assert!(results.is_empty(), "a copy came back: {results:?}");
}

/// The session-start block shows remembered memories first; a search answers by relevance.
#[tokio::test]
async fn results_stay_in_relevance_order() {
    let server = TestServer::start().await;
    let captured = json!({ "capture": "final_message" });
    let kind = FactType::Semantic;
    let best = server
        .seed_vector(Some(BUCKET), "kestrel", captured, kind, None, away(0))
        .await;
    let other = seed_away(&server, "a kestrel seen from the old lighthouse", 9).await;
    let (results, _) = searched(&server, "kestrel").await;
    assert_eq!(ids(&results), [best, other]);
}

/// The second read ranks deeper, so it orders the memories otherwise: here the last one ahead of
/// some of the nine. It only takes the place the copy held.
#[tokio::test]
async fn the_deeper_read_only_fills_places() {
    let server = TestServer::start().await;
    // Nearest the query, and found by the vector search alone.
    for step in 0..18 {
        seed_away(&server, &format!("merlin {step}"), step).await;
    }
    let mut first = Vec::new();
    for step in 18..27 {
        let padding = "over the cliff ".repeat(usize::from(step));
        let id = seed_away(&server, &format!("kestrel {step} {padding}"), step).await;
        first.push(id);
    }
    let last = format!("kestrel 26 {}", "over the cliff ".repeat(26));
    seed_away(&server, &last, 27).await;
    for step in 28..32 {
        seed_away(&server, &format!("merlin {step}"), step).await;
    }
    // The best full-text match, with more than 30 vectors nearer than its own.
    let filler = seed_away(&server, "kestrel", 40).await;

    let (results, record) = searched(&server, "kestrel").await;
    assert_eq!(record["settings"]["caps"]["retrieved"], 200);
    let shown = ids(&results);
    assert_eq!(shown[..8], first[..8]);
    assert!(
        results[8]["content"]
            .as_str()
            .unwrap()
            .starts_with("kestrel 26")
    );
    assert_eq!(shown[9], filler);
    assert_eq!(shown.len(), 10);
}

/// Production's largest group of copies, 98, leading both searches.
#[tokio::test]
async fn the_largest_group_leaves_room_for_nine_other_texts() {
    for (query, embedder) in [("kestrel", true), ("?!", true), ("kestrel", false)] {
        let server = if embedder {
            TestServer::start().await
        } else {
            TestServer::start_without_embedder().await
        };
        for step in 1..=12 {
            seed_away(&server, &format!("a kestrel on ledge {step}"), step).await;
        }
        let (results, record) = searched(&server, query).await;
        assert_eq!(results.len(), 10, "{query}");
        assert_eq!(record["settings"]["caps"]["retrieved"], 10, "{query}");

        for _ in 0..98 {
            seed_away(&server, "kestrel", 0).await;
        }
        let (results, record) = searched(&server, query).await;
        let texts: std::collections::HashSet<_> =
            results.iter().map(|r| r["content"].to_string()).collect();
        assert_eq!((results.len(), texts.len()), (10, 10), "{query}");
        assert_eq!(record["settings"]["caps"]["retrieved"], 200, "{query}");
        assert_eq!(record["results"].as_array().unwrap().len(), 107, "{query}");
        if embedder {
            let requests = server.embedder.received_requests().await.unwrap();
            assert_eq!(requests.len(), 2, "one embed for each recall");
        }
    }
}
