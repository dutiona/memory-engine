//! `forget` and `set_level` on a prompt's negative ID over HTTP (#1339, #1351): a prompt's forget
//! hides it and every prompt of its text; a prompt has no level.

mod common;

use common::{TestServer, event};
use serde_json::{Value, json};

fn project() -> Vec<(&'static str, Vec<u8>)> {
    vec![
        ("ME-Project-Root", b"/work/fixture-home/dev/proj".to_vec()),
        ("ME-Project-Dev-Root", b"/work/fixture-home/dev".to_vec()),
        (
            "ME-Project-Origin-Url",
            b"https://example.com/example/proj.git".to_vec(),
        ),
    ]
}

/// A prompt of an ended session of the fixture's project.
async fn asked(server: &TestServer, n: u32, text: &str) {
    let session = format!("session-{n}");
    // The session ends after its prompt: a prompt that came after the end would open a new one.
    for (name, id, after) in [("user-prompt-submit", "p", 0), ("session-end", "e", 5)] {
        let fixture = event(name, &format!("{id}{n}"), i64::from(n) * 10 + after, 1).json(|v| {
            v["session_id"] = json!(session);
            if name == "user-prompt-submit" {
                v["prompt"] = json!(text);
            }
        });
        let posted = server.post_event("laptop", &fixture).await;
        assert!(posted.is(204, Some("stored")), "{posted:?}");
    }
}

async fn call(server: &TestServer, inside: bool, tool: &str, args: Value) -> common::Reply {
    let facts = if inside { project() } else { Vec::new() };
    let borrowed: Vec<(&str, &[u8])> = facts.iter().map(|(n, v)| (*n, v.as_slice())).collect();
    server.tool_with("laptop", &borrowed, tool, args).await
}

async fn prompts(server: &TestServer, query: &str) -> Vec<(i64, String)> {
    let reply = call(server, true, "recall", json!({ "query": query })).await;
    assert!(!reply.is_error, "{reply:?}");
    reply.json()["prompts"]
        .as_array()
        .map(|found| {
            found
                .iter()
                .map(|p| {
                    (
                        p["id"].as_i64().unwrap(),
                        p["content"].as_str().unwrap().to_owned(),
                    )
                })
                .collect()
        })
        .unwrap_or_default()
}

#[tokio::test]
async fn a_forgotten_prompt_and_the_prompts_of_its_text_leave_recall() {
    let server = TestServer::start_without_embedder().await;
    asked(&server, 1, "run the kestrel survey again please").await;
    asked(&server, 2, "run the kestrel survey again please").await;
    asked(&server, 3, "where does the kestrel hunt at dusk").await;
    let found = prompts(&server, "kestrel").await;
    assert_eq!(found.len(), 2, "one text once: {found:?}");
    let (id, _) = found
        .iter()
        .find(|(_, text)| text.starts_with("run the"))
        .unwrap()
        .clone();
    let forget = json!({ "id": id, "reason": "typed by mistake" });

    // From outside its project a prompt answers as a missing one, and stays.
    let outside = call(&server, false, "forget", forget.clone()).await;
    assert_eq!(outside.body, "not found");
    assert_eq!(prompts(&server, "kestrel").await.len(), 2);

    let reply = call(&server, true, "forget", forget.clone()).await;
    assert_eq!(reply.body, "forgotten", "{reply:?}");
    let record = server.records().pop().unwrap().1;
    assert_eq!(record["prompt_ids"], json!([id]));
    assert_eq!(record["fact_ids"], json!([]));
    // Both prompts of that text are gone; the other one stays.
    let left = prompts(&server, "kestrel").await;
    assert_eq!(left.len(), 1);
    assert_eq!(left[0].1, "where does the kestrel hunt at dusk");
    let again = call(&server, true, "forget", forget).await;
    assert_eq!(again.body, "already forgotten");
    // Read by its ID, a forgotten prompt is not found.
    let read = call(&server, true, "recall", json!({ "id": id })).await;
    assert_eq!(read.body, "not found");
}

#[tokio::test]
async fn set_level_refuses_a_prompt() {
    let server = TestServer::start_without_embedder().await;
    asked(&server, 1, "run the kestrel survey again please").await;
    let (id, _) = prompts(&server, "kestrel").await.remove(0);
    let reply = call(
        &server,
        true,
        "set_level",
        json!({ "id": id, "level": "user" }),
    )
    .await;
    assert!(reply.is_error, "{reply:?}");
    assert!(
        reply.body.contains("a prompt stays in its project"),
        "{}",
        reply.body
    );
    assert_eq!(prompts(&server, "kestrel").await.len(), 1);
}
