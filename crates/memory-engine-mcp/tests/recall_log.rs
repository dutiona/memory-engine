//! The model recall record (ADR-0020 section 9, #1029): beside the fact IDs, a `recall` call's
//! record keeps its query, the project argument, the two Homes it read, the retrieval settings
//! as run and the results with their per-channel ranks and scores.

mod common;

use common::TestServer;
use serde_json::json;

#[tokio::test]
async fn a_recall_record_holds_its_query_scope_settings_and_channels() {
    let server = TestServer::start().await;
    let first = server
        .seed(
            Some("unscoped:laptop"),
            "kestrel nests on the north cliff",
            json!({}),
        )
        .await;
    server
        .seed(
            Some("user:alice"),
            "kestrel prefers the cold wind",
            json!({}),
        )
        .await;
    server
        .seed(
            Some("unscoped:laptop"),
            "unrelated words about a lock file",
            json!({}),
        )
        .await;

    let reply = server
        .tool("laptop", "recall", json!({ "query": "kestrel" }))
        .await;
    assert!(!reply.is_error, "{reply:?}");

    let records = server.records();
    let record = &records[0].1;
    assert_eq!(record["call"], reply.call);
    assert_eq!(record["query"], "kestrel");
    assert!(record["project_arg"].is_null(), "{record}");
    assert_eq!(record["scope"], json!(["unscoped:laptop", "user:alice"]));
    let settings = &record["settings"];
    assert_eq!(settings["mode"], "hybrid");
    assert!(settings["degraded"].is_null(), "{settings}");
    assert_eq!(settings["caps"]["results"], 10);
    assert_eq!(settings["fusion"]["rrf_k"], 60);
    assert_eq!(
        settings["embedding_space"]["model"],
        server
            .provider
            .as_ref()
            .map(|p| {
                use memory_engine::traits::EmbeddingProvider as _;
                p.fingerprint().model
            })
            .unwrap(),
        "the space is the provider's identity"
    );

    let results = record["results"].as_array().unwrap();
    let ids: Vec<i64> = results.iter().map(|r| r["id"].as_i64().unwrap()).collect();
    assert_eq!(record["fact_ids"], json!(ids), "the IDs stay");
    assert!(ids.contains(&first));
    for (i, result) in results.iter().enumerate() {
        assert_eq!(result["rank"], i + 1);
        assert!(result["fused"].as_f64().unwrap() > 0.0, "{result}");
    }
    let both = results
        .iter()
        .find(|r| r["id"] == first)
        .expect("the fact was found");
    assert!(both["fts"]["rank"].as_u64().unwrap() >= 1, "{both}");
    assert!(both["vector"]["rank"].as_u64().unwrap() >= 1, "{both}");
}

#[tokio::test]
async fn a_degraded_recall_record_names_its_cause() {
    let server = TestServer::start().await;
    let id = server
        .seed(Some("unscoped:laptop"), "kestrel", json!({}))
        .await;
    server.embedder.reset().await;
    wiremock::Mock::given(wiremock::matchers::any())
        .respond_with(wiremock::ResponseTemplate::new(500))
        .mount(&server.embedder)
        .await;

    let reply = server
        .tool("laptop", "recall", json!({ "query": "kestrel" }))
        .await;
    assert!(!reply.is_error, "{reply:?}");

    let record = &server.records()[0].1;
    assert_eq!(record["settings"]["mode"], "full-text only");
    assert_eq!(record["settings"]["degraded"], "embedder down");
    assert!(record["settings"]["fusion"].is_null(), "{record}");
    let result = &record["results"][0];
    assert_eq!(result["id"], id);
    assert!(
        result["vector"].is_null(),
        "no vector channel ran: {result}"
    );
    assert!(result["fts"]["rank"].as_u64().unwrap() >= 1, "{result}");
}

/// The embedding space's served digest is 64 hex digits; the payload scrub must leave it whole,
/// or two incompatible spaces would log alike.
#[tokio::test]
async fn the_served_digest_survives_the_event_scrub() {
    use memory_engine::types::{EventType, NewEvent};

    let server = TestServer::start().await;
    let sha = "a3f1b2c4d5e6f7a8".repeat(4);
    server
        .engine
        .ingest_at(
            "unscoped:laptop",
            &NewEvent {
                timestamp: memory_engine::types::Timestamp::now(),
                event_type: EventType::MemoryOp,
                payload: json!({ "settings": { "embedding_space": { "served": { "artifact_sha256": sha } } } }),
                source: "mcp".to_owned(),
                session_id: None,
                scope_id: 1,
                origin_node_id: "mcp".to_owned(),
                sequence_id: 0,
                created_at: None,
            },
        )
        .await
        .unwrap();
    let record = &server.records()[0].1;
    assert_eq!(
        record["settings"]["embedding_space"]["served"]["artifact_sha256"],
        sha.as_str()
    );
}

/// A copy is not shown, and the record says which memory stands for it (#1297).
#[tokio::test]
async fn copies_are_logged_with_the_memory_that_stands_for_them() {
    let server = TestServer::start().await;
    let mut copies = Vec::new();
    for content in [
        "kestrel nests here",
        "Kestrel nests here",
        "kestrel nests here",
        "kestrel on the cliff",
        "kestrel in the wind",
    ] {
        let id = server
            .seed(Some("unscoped:laptop"), content, json!({}))
            .await;
        if content.ends_with("nests here") {
            copies.push(id);
        }
    }
    let reply = server
        .tool("laptop", "recall", json!({ "query": "kestrel" }))
        .await;
    assert!(!reply.is_error, "{reply:?}");
    let record = server.records().pop().unwrap().1;
    let shown = record["fact_ids"].as_array().unwrap();
    assert_eq!(shown.len(), 3, "{record}");
    let results = record["results"].as_array().unwrap();
    assert_eq!(results.len(), 5, "{record}");
    let newest = copies.pop().unwrap();
    assert!(shown.contains(&json!(newest)), "{record}");
    for entry in results {
        if copies.contains(&entry["id"].as_i64().unwrap()) {
            assert_eq!(entry["left_out"], "same text", "{entry}");
            assert_eq!(entry["same_as"], newest, "{entry}");
        } else {
            assert!(entry.get("same_as").is_none(), "{entry}");
        }
    }
}

/// The query `docs/reference/recall-log.sql` documents runs against the schema, so it cannot drift
/// from it: two main-agent prompts, one subagent prompt and one linked `recall` call in a session.
#[tokio::test]
async fn the_documented_query_counts_prompts_and_model_recalls_per_session() {
    use common::{event, fixture};

    let server = TestServer::start().await;
    let recall = server
        .tool("laptop", "recall", json!({ "query": "kestrel" }))
        .await;
    let linking = event("post-tool-use-mcp-me-recall", "tool", 3, 1).json(|v| {
        v["tool_response"] =
            json!([{ "type": "text", "text": format!("call {}\n{{}}", recall.call) }]);
    });
    for posted in [
        event("user-prompt-submit", "p1", 0, 1),
        event("user-prompt-submit", "p2", 5, 1),
        event("subagent-start", "sub", 6, 1),
        linking,
    ] {
        let sent = server.post_event("laptop", &posted).await;
        assert!(sent.is(204, Some("stored")), "{}: {sent:?}", posted.id());
    }

    let session = fixture("user-prompt-submit").json_value()["session_id"]
        .as_str()
        .unwrap()
        .to_owned();
    assert_eq!(
        documented_rows(&server),
        [("laptop".to_owned(), session, 2, 1)]
    );
}

/// The bytes a cut result showed are in the record, since the passage cannot be worked out again
/// once its rule changes (#1245).
#[tokio::test]
async fn a_cut_result_is_logged_with_the_bytes_shown() {
    let server = TestServer::start().await;
    let short = server
        .seed(Some("unscoped:laptop"), "kestrel", json!({}))
        .await;
    let recall = async |query: &str| {
        let reply = server
            .tool("laptop", "recall", json!({ "query": query }))
            .await;
        assert!(!reply.is_error, "{reply:?}");
        (reply.json(), server.records().pop().unwrap().1)
    };
    let (_, record) = recall("kestrel").await;
    assert_eq!(record["settings"]["caps"]["item_bytes"], 3_000);
    assert!(record.get("cut").is_none(), "{record}");

    let content = format!("{0}kestrel {0}", "lorem ipsum ".repeat(1_000));
    let long = server
        .seed(Some("unscoped:laptop"), &content, json!({}))
        .await;
    let (answer, record) = recall("kestrel").await;
    let results = answer["results"].as_array().unwrap();
    let part = &results.iter().find(|r| r["id"] == long).unwrap()["truncated"];
    assert_eq!(
        record["cut"],
        json!([{ "id": long, "from": part["from"], "to": part["to"] }])
    );
    assert!(
        record["fact_ids"]
            .as_array()
            .unwrap()
            .contains(&json!(short))
    );
    assert!(!record.to_string().contains("lorem"), "{record}");
}

/// The switch-on ratio counts searches: reading by id what a search found is not another one (#1245).
#[tokio::test]
async fn a_read_by_id_is_not_a_model_initiated_recall() {
    use common::event;

    let server = TestServer::start().await;
    let id = server
        .seed(Some("unscoped:laptop"), "kestrel", json!({}))
        .await;
    let prompt = server
        .post_event("laptop", &event("user-prompt-submit", "p1", 0, 1))
        .await;
    assert!(prompt.is(204, Some("stored")), "{prompt:?}");
    for (at, args, recalls) in [
        (3, json!({ "query": "kestrel" }), 1),
        (4, json!({ "id": id }), 1),
        (5, json!({ "id": 999_999 }), 1),
        (6, json!({ "id": id, "from": 1_000 }), 1),
        (7, json!({ "id": id, "from": -1 }), 1),
    ] {
        let call = server.tool("laptop", "recall", args).await.call;
        let linking = event("post-tool-use-mcp-me-recall", &format!("t{at}"), at, 1).json(|v| {
            v["tool_response"] = json!([{ "type": "text", "text": format!("call {call}\n{{}}") }]);
        });
        let sent = server.post_event("laptop", &linking).await;
        assert!(sent.is(204, Some("stored")), "{sent:?}");
        let rows = documented_rows(&server);
        assert_eq!(rows.len(), 1, "{rows:?}");
        assert_eq!((rows[0].2, rows[0].3), (1, recalls), "after {at}");
    }
    assert_eq!(
        server.number("SELECT count(*) FROM lifecycle_receipts WHERE call_event IS NOT NULL"),
        5,
        "every call is linked"
    );
}

/// The documented query's rows: machine, session, main-agent prompts, model recalls.
fn documented_rows(server: &common::TestServer) -> Vec<(String, String, i64, i64)> {
    let sql = include_str!("../../../docs/reference/recall-log.sql");
    let conn = rusqlite::Connection::open(server.db()).unwrap();
    conn.prepare(sql)
        .unwrap()
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))
        .unwrap()
        .map(Result::unwrap)
        .collect()
}

/// `docs/reference/session-starts.sql` counts a start by what the server did with it (#1248), and
/// leaves out what is no start of the last seven days, or one whose event may still be on its way.
#[tokio::test]
async fn the_documented_query_counts_the_starts_that_got_an_answer() {
    use common::an_embedding;
    use memory_engine::types::{Duration, Timestamp};

    let server = TestServer::start().await;
    assert_eq!(starts(&server), [("(total)".to_owned(), [0; 5])]);

    let aged = |name: &str, id: &str, age: Duration| {
        common::event(name, id, 0, 1)
            .header("ME-Event-Time", &(Timestamp::now() - age).to_utc_seconds())
    };
    let start = |id: &str, age| aged("session-start-startup", id, age);
    let post = async |machine: &str, event| {
        let posted = server.post_event(machine, &event).await;
        assert!(posted.is(204, Some("stored")), "{}: {posted:?}", event.id());
    };
    let hours = Duration::hours;

    let home = "user:alice/project:example.com%2Fexample%2Fproj";

    // Answered: with nothing relevant, then with a memory, then the same start read again.
    let nothing = start("nothing", hours(6));
    let answer = server.read_context("laptop", &nothing, None).await;
    assert_eq!(answer.status_line(), "memory: OK, nothing relevant");
    server.seed(Some(home), "kestrel", json!({})).await;
    let memory = start("memory", hours(5));
    let answer = server.read_context("laptop", &memory, None).await;
    assert!(answer.block().unwrap().contains("kestrel"), "{answer:?}");
    server.read_context("laptop", &memory, None).await;
    // Two starts in one second: the later one failed, and its event arrives first.
    let other = start("other", hours(4));
    server.read_context("desktop", &other, None).await;
    let later = other
        .clone()
        .header("ME-Event-Id", "later")
        .header("ME-Event-Seq", "2");
    post("desktop", later).await;
    post("desktop", other).await;

    // Timed out: the client leaves while the embedder still works, on the seed of a new memory.
    server.seed(Some(home), "harrier", json!({})).await;
    let slow = || an_embedding().set_delay(std::time::Duration::from_secs(3));
    server.mount_embedder(slow(), slow()).await;
    let left = start("left", hours(3));
    let asked = async {
        while server
            .embedder
            .received_requests()
            .await
            .unwrap()
            .is_empty()
        {
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
    };
    tokio::select! {
        biased;
        () = asked => {}
        answer = server.read_context("laptop", &left, None) => panic!("{answer:?}"),
    }
    // An embedder that never comes is still an answer, from the full text.
    let fallback = start("fallback", hours(4));
    let answer = server.read_context("laptop", &fallback, None).await;
    assert!(answer.block().unwrap().contains("harrier"), "{answer:?}");

    // A row is written after its answer.
    let written = async {
        while server.number("SELECT count(*) FROM recall_injections") < 5 {
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
    };
    tokio::time::timeout(std::time::Duration::from_secs(60), written)
        .await
        .expect("a row for each read");

    for counted in [nothing, memory, left, fallback] {
        post("laptop", counted).await;
    }
    // No row: a start whose event alone arrived, here under an ID another machine's read has too.
    post("desktop", start("memory", hours(5))).await;
    post("laptop", start("silent", hours(2))).await;
    // Not counted: an imported copy, another kind, a subagent, too young, too old.
    server.sql(
        "INSERT INTO events (timestamp, event_type, payload, source) \
         SELECT timestamp, event_type, payload, 'backfill' FROM events \
         WHERE json_extract(payload, '$.event_id') = 'silent'",
    );
    post("laptop", start("young", Duration::minutes(30))).await;
    post("laptop", start("old", hours(8 * 24))).await;
    post("laptop", aged("subagent-start", "subagent", hours(2))).await;
    post("laptop", aged("session-end", "end", hours(2))).await;

    // starts, answered, timed out, no row, failures in a row up to the newest
    assert_eq!(
        starts(&server),
        [
            ("desktop".to_owned(), [3, 1, 0, 2, 1]),
            ("laptop".to_owned(), [5, 3, 1, 1, 2]),
            ("(total)".to_owned(), [8, 4, 1, 3, 3]),
        ]
    );
}

/// The rows of `docs/reference/session-starts.sql`: the machine, then its five counts.
fn starts(server: &TestServer) -> Vec<(String, [i64; 5])> {
    let sql = include_str!("../../../docs/reference/session-starts.sql");
    let conn = rusqlite::Connection::open(server.db()).unwrap();
    let mut query = conn.prepare(sql).unwrap();
    let columns: Vec<&str> = query.column_names().collect();
    assert_eq!(
        columns.join(" "),
        "machine starts answered timed_out no_row last_failed"
    );
    query
        .query_map([], |r| {
            let mut counts = [0; 5];
            for (i, count) in counts.iter_mut().enumerate() {
                *count = r.get(i + 1)?;
            }
            Ok((r.get(0)?, counts))
        })
        .unwrap()
        .map(Result::unwrap)
        .collect()
}

/// The switch-on ratio is over the live cohort (#1247): importing history, whose prompts can never
/// have a model-initiated recall, must not move the documented query's result.
#[tokio::test]
async fn importing_a_backfilled_session_leaves_the_documented_query_unchanged() {
    use common::{event, token};

    let server = TestServer::start_with_denylist(&["never-present-literal"]).await;
    let posted = server
        .post_event("laptop", &event("user-prompt-submit", "p1", 0, 1))
        .await;
    assert!(posted.is(204, Some("stored")), "{posted:?}");
    let before = documented_rows(&server);
    assert_eq!(before.len(), 1, "{before:?}");

    let session = "52c6c7b7-c890-43ec-81a5-a1cf99d3cc84";
    let upload = |mode: &str, preview: Option<&str>| {
        let mut request = server
            .client
            .post(format!("{}/backfill/uploads", server.url))
            .bearer_auth(token("laptop"))
            .header("ME-Harness", "claude-code")
            .header("ME-Backfill-Kind", "transcript")
            .header("ME-Backfill-Mode", mode)
            .header(
                "ME-Backfill-Source",
                format!("projects/-work-fixture-p/{session}.jsonl"),
            )
            .header("ME-Client-Version", "0.1.0")
            .header("ME-Project-Root", "/work/fixture/p")
            .header("ME-Project-Dev-Root", "/work/fixture")
            .header("ME-Project-Origin-Url", "https://example.com/example/p.git")
            .body(
                std::fs::read(format!(
                    "{}/tests/fixtures/claude-code-transcripts/-work-fixture-p/{session}.jsonl",
                    env!("CARGO_MANIFEST_DIR")
                ))
                .unwrap(),
            );
        if let Some(preview) = preview {
            request = request.header("ME-Backfill-Preview", preview);
        }
        request
    };
    let dry: serde_json::Value = upload("dry-run", None)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let preview = dry["preview"]
        .as_str()
        .unwrap_or_else(|| panic!("{dry}"))
        .to_owned();
    let write: serde_json::Value = upload("write", Some(&preview))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(write["committed"], true, "{write}");

    let conn = rusqlite::Connection::open(server.db()).unwrap();
    let imported: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM events WHERE source = 'backfill' AND session_id = ?1
                AND json_extract(payload, '$.kind') = 'prompt'
                AND json_extract(payload, '$.actor') = 'main'",
            [session],
            |r| r.get(0),
        )
        .unwrap();
    assert!(imported > 0, "the import holds a main-agent prompt");
    assert_eq!(documented_rows(&server), before);
}
