//! What one `recall` answer may hold (ADR-0020 §8, #1245): a search cuts each memory to the passage
//! that matched, and a read by id gives one memory in full, piece by piece, under a search's
//! visibility.

mod common;

use common::{Reply, TestServer};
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
