//! `forget(id, reason)` over HTTP (ADR-0020 §8, ADR-0021 §5, #1023): a retraction behind a
//! tombstone, never a deletion. These calls send no project facts, so every session is
//! keyless: its Homes are its machine's bucket and `user:alice`.

mod common;

use common::TestServer;
use serde_json::{Value, json};

const PROJECT_KEY: &str = "github.com/example/project";
const PROJECT_HOME: &str = "user:alice/project:github.com%2Fexample%2Fproject";

fn remembered_id(reply: &common::Reply) -> i64 {
    reply.body.split(' ').nth(1).unwrap().parse().unwrap()
}

async fn remember(server: &TestServer, content: &str) -> i64 {
    let reply = server
        .tool("laptop", "remember", json!({ "content": content }))
        .await;
    assert!(!reply.is_error, "{reply:?}");
    remembered_id(&reply)
}

async fn recall_ids(server: &TestServer, query: &str) -> Vec<i64> {
    let reply = server
        .tool("laptop", "recall", json!({ "query": query }))
        .await;
    assert!(!reply.is_error, "{reply:?}");
    reply.json()["results"]
        .as_array()
        .unwrap()
        .iter()
        .map(|r| r["id"].as_i64().unwrap())
        .collect()
}

async fn forget(server: &TestServer, machine: &str, id: i64) -> common::Reply {
    server
        .tool(machine, "forget", json!({ "id": id, "reason": "it moved" }))
        .await
}

#[tokio::test]
async fn forget_retracts_a_bucket_memory() {
    let server = TestServer::start().await;
    let id = remember(&server, "the kestrel nests on the north ledge").await;
    assert_eq!(recall_ids(&server, "kestrel").await, vec![id]);
    let reply = forget(&server, "laptop", id).await;
    assert!(!reply.is_error, "{reply:?}");
    assert_eq!(reply.body, "forgotten");
    assert_eq!(recall_ids(&server, "kestrel").await, Vec::<i64>::new());
    let fact = server.engine.get_fact(id).await.expect("the row stays");
    assert!(
        fact.t_expired.is_some() && fact.t_invalid.is_some(),
        "{fact:?}"
    );
    let source = fact.source_event_id.expect("the remember record");
    assert!(
        server
            .records()
            .iter()
            .any(|(record, ..)| *record == source),
        "the remember record stays"
    );
}

#[tokio::test]
async fn forget_retracts_an_identical_copy_too() {
    let server = TestServer::start().await;
    let first = remember(&server, "the kestrel nests on the north ledge").await;
    let second = remember(&server, "the kestrel nests on the north ledge").await;
    assert_ne!(first, second);
    assert_eq!(forget(&server, "laptop", first).await.body, "forgotten");
    assert_eq!(recall_ids(&server, "kestrel").await, Vec::<i64>::new());
}

#[tokio::test]
async fn the_call_is_recorded_with_the_retraction() {
    let server = TestServer::start().await;
    let id = remember(&server, "the kestrel nests").await;
    let reply = forget(&server, "laptop", id).await;
    let records = server.records();
    let (record, payload, scope) = records
        .iter()
        .find(|(_, p, _)| p["tool"] == "forget")
        .expect("a forget record");
    assert_eq!(payload["call"], reply.call.as_str());
    assert_eq!(payload["machine"], "laptop");
    assert_eq!(payload["fact_ids"], json!([id]));
    assert!(
        payload.get("reason").is_none(),
        "the reason stays out of the log"
    );
    assert_eq!(scope, "unscoped:laptop");
    let stone = server.engine.explain_fact(id).await.unwrap().state;
    let memory_engine::inspect::FactState::Expired {
        reason:
            memory_engine::inspect::ExpiredReason::Forgotten {
                reason,
                record_event_id,
                ..
            },
    } = stone
    else {
        panic!("explained as forgotten: {stone:?}");
    };
    assert_eq!(record_event_id, Some(*record));
    assert_eq!(reason.as_deref(), Some("it moved"));
}

#[tokio::test]
async fn a_second_forget_answers_already_forgotten() {
    let server = TestServer::start().await;
    let id = remember(&server, "the kestrel nests").await;
    forget(&server, "laptop", id).await;
    let reply = forget(&server, "laptop", id).await;
    assert!(!reply.is_error, "{reply:?}");
    assert_eq!(reply.body, "already forgotten");
}

#[tokio::test]
async fn forget_acts_at_the_user_level_from_any_machine() {
    let server = TestServer::start().await;
    let id = server
        .seed(Some("user:alice"), "the kestrel nests", json!({}))
        .await;
    assert_eq!(forget(&server, "desktop", id).await.body, "forgotten");
}

/// C7 and C17 (ADR-0021): a missing id, a negative id, a root fact, another machine's bucket
/// and a project the session reached only through `recall(project:)` answer the same.
#[tokio::test]
async fn forget_and_set_level_answer_not_found_alike() {
    let server = TestServer::start().await;
    let at_root = server.seed(None, "kestrel at the root", json!({})).await;
    let desktops = server
        .seed(Some("unscoped:desktop"), "kestrel on desktop", json!({}))
        .await;
    let in_project = server
        .seed(Some(PROJECT_HOME), "kestrel in the project", json!({}))
        .await;
    let swapped = server
        .tool(
            "laptop",
            "recall",
            json!({ "query": "kestrel", "project": PROJECT_KEY }),
        )
        .await;
    assert!(
        swapped.body.contains(&in_project.to_string()),
        "{swapped:?}"
    );
    let ids = [999_999, -1, at_root, desktops, in_project];
    let mut bodies = Vec::new();
    for id in ids {
        let reply = forget(&server, "laptop", id).await;
        assert!(!reply.is_error, "forget {id}: {reply:?}");
        bodies.push(reply.body);
        let reply = server
            .tool("laptop", "set_level", json!({ "id": id, "level": "user" }))
            .await;
        // A negative ID is a prompt's (#1339): refused whether or not one exists.
        if id < 0 {
            assert!(reply.is_error && reply.body.contains("prompt"), "{reply:?}");
            continue;
        }
        assert!(!reply.is_error, "set_level {id}: {reply:?}");
        bodies.push(reply.body);
    }
    assert!(bodies.iter().all(|b| b == "not found"), "{bodies:?}");
    let moves: Vec<Value> = server
        .records()
        .into_iter()
        .map(|(_, payload, _)| payload)
        .filter(|p| p["tool"] == "set_level" && p.get("fact_ids").is_some())
        .collect();
    let ids = ids.map(|id| (id >= 0).then_some(id));
    assert_eq!(moves.len(), ids.iter().flatten().count(), "{moves:?}");
    for (payload, id) in moves.iter().zip(ids.into_iter().flatten()) {
        assert_eq!(payload["fact_ids"], json!([id]), "{payload}");
        assert!(
            payload.get("error").is_none() && payload.get("from").is_none(),
            "not found is not a failure and not a move: {payload}"
        );
    }
    for id in [at_root, desktops, in_project] {
        let fact = server.engine.get_fact(id).await.unwrap();
        assert!(fact.t_expired.is_none(), "{id} untouched");
        assert!(
            matches!(
                server.engine.explain_fact(id).await.unwrap().state,
                memory_engine::inspect::FactState::Active
            ),
            "{id}: no tombstone"
        );
    }
}

/// The acceptance: importing a forgotten memory's file again leaves it absent.
#[tokio::test]
async fn a_forgotten_import_stays_out_when_the_importer_reruns() {
    let server = TestServer::start().await;
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(
        dir.path().join("kestrel.md"),
        "---\nmetadata:\n  type: project\n---\nThe kestrel nests on the north ledge.\n",
    )
    .unwrap();
    let import = async |scope: &str| {
        let config = memory_engine::BootstrapConfig {
            scope: Some(scope.into()),
            ..Default::default()
        };
        let report = server
            .engine
            .bootstrap_memory_directory(dir.path(), &config)
            .await;
        let sums = report.unwrap().totals();
        (sums.created, sums.blocked)
    };
    assert_eq!(import("unscoped:laptop").await, (1, 0));
    let id = recall_ids(&server, "kestrel").await[0];
    assert_eq!(forget(&server, "laptop", id).await.body, "forgotten");
    assert_eq!(import("unscoped:laptop").await, (0, 0), "the file is known");
    assert_eq!(import("user:alice").await, (0, 1), "its text is blocked");
    assert_eq!(recall_ids(&server, "kestrel").await, Vec::<i64>::new());
}

#[tokio::test]
async fn remember_after_forget_stores_a_new_memory() {
    let server = TestServer::start().await;
    let id = remember(&server, "the kestrel nests").await;
    forget(&server, "laptop", id).await;
    let again = remember(&server, "the kestrel nests").await;
    assert_ne!(again, id);
    assert_eq!(recall_ids(&server, "kestrel").await, vec![again]);
}

#[tokio::test]
async fn forget_refuses_bad_arguments_and_records_why() {
    let server = TestServer::start().await;
    for (args, needle) in [
        (json!({}), "missing field"),
        (json!({ "id": 1 }), "reason"),
        (json!({ "id": 1, "reason": "  " }), "reason"),
        (json!({ "id": "1", "reason": "r" }), "invalid type"),
        (json!({ "id": 1, "reason": "r", "level": "user" }), "level"),
    ] {
        let reply = server.tool("laptop", "forget", args.clone()).await;
        assert!(reply.is_error, "{args}: {reply:?}");
        assert!(reply.body.contains(needle), "{args}: {reply:?}");
    }
    let refusals: Vec<Value> = server
        .records()
        .into_iter()
        .filter(|(_, p, _)| p["tool"] == "forget")
        .map(|(_, p, _)| p)
        .collect();
    assert_eq!(refusals.len(), 5);
    assert!(refusals.iter().all(|p| p.get("error").is_some()));
}

#[tokio::test]
async fn a_forget_whose_record_fails_changes_nothing() {
    let server = TestServer::start().await;
    let id = remember(&server, "the kestrel nests").await;
    server.refuse_event_writes();
    let reply = forget(&server, "laptop", id).await;
    assert!(reply.is_error, "{reply:?}");
    assert!(
        server
            .engine
            .get_fact(id)
            .await
            .unwrap()
            .t_expired
            .is_none()
    );
    assert!(matches!(
        server.engine.explain_fact(id).await.unwrap().state,
        memory_engine::inspect::FactState::Active
    ));
}

/// The text of a model tool's answer over the binary, its call line removed.
fn text(response: &Value) -> String {
    let text = response["result"]["content"][0]["text"]
        .as_str()
        .unwrap_or_else(|| panic!("no tool result in {response}"));
    text.split_once('\n').unwrap().1.to_owned()
}

/// The operator's `erase --machine`, through the engine, with the server stopped.
fn erase_machine(db: &std::path::Path, machine: &str) -> memory_engine::types::EraseReport {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .build()
        .unwrap();
    #[allow(
        clippy::disallowed_methods,
        reason = "the test stands in for the operator's `erase` command, run with the server stopped"
    )]
    runtime.block_on(async {
        let mut engine = memory_engine::MemoryEngine::builder(common::DIM)
            .path(db)
            .build()
            .unwrap();
        let report = engine
            .erase(&memory_engine::types::EraseTarget::Machine(machine.into()))
            .await
            .unwrap();
        engine.close().await.unwrap();
        report
    })
}

/// #1136: a machine whose name reads as high-entropy keeps it in every call record and memory, so
/// the operator's `erase --machine` (run here through the engine, the server stopped) takes the
/// records and memories it filed outside its bucket too; the other machine's rows stay.
#[test]
fn erasing_a_random_looking_machine_takes_its_records_and_memories() {
    let scrambled = "q7m2x9k4v8w3z6p1r5t0y8u2";
    let dir = tempfile::tempdir().unwrap();
    let tokens = common::write_token_file(dir.path(), &[scrambled, "laptop"]);
    let mut server = common::ServerProcess::spawn_with_token_file(dir.path(), &tokens, &[], &[]);
    server.wait_ready().unwrap();
    for (machine, marker) in [(scrambled, "beekeeper"), ("laptop", "owlkeeper")] {
        let user = text(&server.tool(
            machine,
            "remember",
            &json!({ "content": format!("the {marker} works at the user level"), "level": "user" }),
        ));
        assert!(user.starts_with("stored "), "{user}");
        let bucket = text(&server.tool(
            machine,
            "remember",
            &json!({ "content": format!("the {marker} works in the bucket") }),
        ));
        let id: i64 = bucket.split(' ').nth(1).unwrap().parse().unwrap();
        server.tool(machine, "recall", &json!({ "query": marker }));
        let forgot = text(&server.tool(
            machine,
            "forget",
            &json!({ "id": id, "reason": "it moved" }),
        ));
        assert_eq!(forgot, "forgotten");
    }
    assert!(server.terminate().success(), "{}", server.stderr());
    let db = dir.path().join("memory.db");
    let count = |sql: &str| -> i64 {
        rusqlite::Connection::open(&db)
            .unwrap()
            .query_row(sql, [], |r| r.get(0))
            .unwrap()
    };
    let records = |machine: &str| {
        count(&format!(
            "SELECT COUNT(*) FROM events WHERE source = 'mcp' \
             AND json_extract(payload, '$.machine') = '{machine}'"
        ))
    };
    let memories = |machine: &str| {
        count(&format!(
            "SELECT COUNT(*) FROM facts WHERE json_extract(metadata, '$.machine') = '{machine}'"
        ))
    };
    // Each record names its caller: remember twice, recall and forget.
    assert_eq!(count("SELECT COUNT(*) FROM events WHERE source = 'mcp'"), 8);
    assert_eq!(
        records(scrambled),
        4,
        "the scrambled machine's records name it"
    );
    assert_eq!(records("laptop"), 4);
    assert_eq!(memories(scrambled), 2, "its memories name it");
    assert_eq!(memories("laptop"), 2);

    assert!(erase_machine(&db, scrambled).purged);
    assert_eq!(count("SELECT COUNT(*) FROM events WHERE source = 'mcp'"), 4);
    assert_eq!(records("laptop"), 4, "laptop's records stay");
    assert_eq!(
        count("SELECT COUNT(*) FROM facts"),
        2,
        "laptop's memories alone"
    );
    assert_eq!(memories("laptop"), 2);
    for entry in std::fs::read_dir(dir.path()).unwrap() {
        let path = entry.unwrap().path();
        if path
            .file_name()
            .unwrap()
            .to_string_lossy()
            .starts_with("memory.db")
        {
            let bytes = std::fs::read(&path).unwrap();
            assert!(!common::holds(&bytes, b"beekeeper"), "{}", path.display());
        }
    }
}
