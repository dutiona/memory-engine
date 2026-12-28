//! Redaction over HTTP (#1024, AC2): what `remember`, `forget`, `recall` and every call record
//! store, embed and search holds no secret. Every token-shaped value is built at run time.

mod common;

use common::{
    AC2, TestServer, ac2_token, ghp, holds, holds_no_fragment, machine_token, store_bytes,
};
use serde_json::{Value, json};

const ROOT: &str = "ME-Project-Root";
const DEV: &str = "ME-Project-Dev-Root";
const UPSTREAM: &str = "ME-Project-Upstream-Url";
const ORIGIN: &str = "ME-Project-Origin-Url";

const LAPTOP_DEV: &str = "/home/alice/perso/dev";
const P_KEY: &str = "github.com/example/project";
const P_HOME: &str = "user:alice/project:github.com%2Fexample%2Fproject";

fn stored_id(reply: &common::Reply) -> i64 {
    assert!(!reply.is_error, "{reply:?}");
    reply.body.split(' ').nth(1).unwrap().parse().unwrap()
}

async fn embedder_bodies(server: &TestServer) -> Vec<String> {
    server
        .embedder
        .received_requests()
        .await
        .unwrap()
        .iter()
        .map(|r| String::from_utf8_lossy(&r.body).into_owned())
        .collect()
}

#[tokio::test]
async fn every_ac2_prefix_and_a_machine_token_are_redacted_over_http() {
    let mut server = TestServer::start().await;
    let tokens: Vec<String> = AC2
        .iter()
        .enumerate()
        .map(|(i, (prefix, _))| ac2_token(i, prefix))
        .collect();
    let content = format!(
        "keys {} and {} in use me_types::Fact;",
        tokens.join(" "),
        machine_token()
    );
    let reply = server
        .tool("laptop", "remember", json!({ "content": content }))
        .await;
    let id = stored_id(&reply);
    let placeholders: Vec<String> = AC2
        .iter()
        .map(|(_, rule)| format!("[REDACTED:{rule}]"))
        .collect();
    let want = format!(
        "keys {} and [REDACTED:machine-token] in use me_types::Fact;",
        placeholders.join(" ")
    );
    assert_eq!(server.engine.get_fact(id).await.unwrap().content, want);
    server.wait_drained().await;
    let mut secrets = tokens;
    secrets.push(machine_token());
    for body in embedder_bodies(&server).await {
        for secret in &secrets {
            assert!(!body.contains(secret.as_str()), "the embedder saw {secret}");
        }
    }
    server.stop().await;
    for (name, bytes) in &store_bytes(&server) {
        for secret in &secrets {
            assert!(!holds(bytes, secret.as_bytes()), "{name} holds {secret}");
        }
    }
}

#[tokio::test]
async fn a_refusal_records_the_excerpt_of_its_redacted_message() {
    let server = TestServer::start().await;
    // serde quotes the bad level after "unknown variant `" (17 bytes): the token starts at byte
    // 498, so a cut before redaction would keep 14 bytes of it, too few for any rule.
    let token = ghp();
    let level = format!("{} {token}", "x".repeat(480));
    let reply = server
        .tool(
            "laptop",
            "remember",
            json!({ "content": "kestrel", "level": level }),
        )
        .await;
    assert!(reply.is_error, "{reply:?}");
    let records = server.records();
    let error = records.last().unwrap().1["error"]
        .as_str()
        .unwrap()
        .to_owned();
    assert!(
        error.len() <= 512 && holds_no_fragment(&error, &token),
        "{error}"
    );
}

#[tokio::test]
async fn a_forget_reason_is_redacted_then_cut() {
    let server = TestServer::start().await;
    let id = stored_id(
        &server
            .tool("laptop", "remember", json!({ "content": "kestrel kept" }))
            .await,
    );
    // The token starts at byte 498: a cut before redaction would keep 14 bytes of it, too few
    // for any rule; redacting first leaves the placeholder's start.
    let token = ghp();
    let reason = format!("{} {token} trailing words", "r".repeat(497));
    let reply = server
        .tool("laptop", "forget", json!({ "id": id, "reason": reason }))
        .await;
    assert!(!reply.is_error, "{reply:?}");
    let state = server.engine.explain_fact(id).await.unwrap().state;
    let memory_engine::inspect::FactState::Expired {
        reason: memory_engine::inspect::ExpiredReason::Forgotten { reason, .. },
    } = state
    else {
        panic!("explained as forgotten: {state:?}");
    };
    let reason = reason.unwrap();
    assert_eq!(
        reason,
        format!("{} {}", "r".repeat(497), &"[REDACTED:github-pat]"[..14])
    );
    assert!(holds_no_fragment(&reason, &token), "{reason}");
}

fn facts(pairs: &[(&'static str, String)]) -> Vec<(&'static str, Vec<u8>)> {
    pairs
        .iter()
        .map(|(n, v)| (*n, v.clone().into_bytes()))
        .collect()
}

/// `remember` in a session with `facts`; the call's record, by its call id.
async fn remember_with(
    server: &TestServer,
    facts: &[(&'static str, Vec<u8>)],
) -> (common::Reply, Value, String) {
    let borrowed: Vec<(&str, &[u8])> = facts.iter().map(|(n, v)| (*n, v.as_slice())).collect();
    let reply = server
        .tool_with(
            "laptop",
            &borrowed,
            "remember",
            json!({ "content": "kestrel kept" }),
        )
        .await;
    assert!(!reply.is_error, "{reply:?}");
    let (_, payload, scope) = server
        .records()
        .into_iter()
        .find(|(_, p, _)| p["call"] == reply.call.as_str())
        .expect("the call's record");
    (reply, payload, scope)
}

#[tokio::test]
async fn provenance_keeps_its_paths_and_drops_machine_tokens() {
    let mut server = TestServer::start().await;
    // A dot-free UUID root is kept byte for byte, with and without a key.
    let uuid_root = format!("{LAPTOP_DEV}/9932fd5f-1a85-4237-809b-5e6ae329dda1");
    for with_key in [true, false] {
        let mut pairs = vec![(ROOT, uuid_root.clone())];
        if with_key {
            pairs.push((DEV, LAPTOP_DEV.to_owned()));
        }
        let (_, payload, _) = remember_with(&server, &facts(&pairs)).await;
        assert_eq!(payload["project"]["facts"]["root"], uuid_root, "{payload}");
        assert_eq!(payload["project"]["dropped"], json!({}), "{payload}");
        let key = with_key.then_some("laptop:9932fd5f-1a85-4237-809b-5e6ae329dda1");
        assert_eq!(payload["project"]["key"], json!(key), "{payload}");
    }

    // A root holding a machine token is dropped and flagged; the key comes from what is left.
    let token_root = format!("{LAPTOP_DEV}/{}", machine_token());
    for (origin, key, home) in [
        (
            Some("https://github.com/example/project"),
            Some(P_KEY),
            P_HOME,
        ),
        (None, None, "unscoped:laptop"),
    ] {
        let mut pairs = vec![(ROOT, token_root.clone()), (DEV, LAPTOP_DEV.to_owned())];
        if let Some(origin) = origin {
            pairs.push((ORIGIN, origin.to_owned()));
        }
        let (_, payload, scope) = remember_with(&server, &facts(&pairs)).await;
        let project = &payload["project"];
        assert_eq!(project["dropped"]["root"], "machine_token", "{project}");
        assert!(project["facts"].get("root").is_none(), "{project}");
        assert_eq!(project["key"], json!(key), "{project}");
        assert_eq!(scope, home, "the record sits where the key put it");
    }

    // A checkout named like a token prefix keeps its root and key.
    let sk_root = format!("{LAPTOP_DEV}/sk-learn-tutorial-2024");
    let (_, payload, _) = remember_with(
        &server,
        &facts(&[(ROOT, sk_root.clone()), (DEV, LAPTOP_DEV.to_owned())]),
    )
    .await;
    assert_eq!(payload["project"]["facts"]["root"], sk_root);
    assert_eq!(payload["project"]["key"], "laptop:sk-learn-tutorial-2024");

    // A remote whose host keys to a machine token is dropped; the key falls through.
    let host = format!("ME_{}", "Zq7Xw3Rt9Lp2Vb6Nm4Kc8Hd1Fs5Gj0Ay");
    let remote = format!("https://{host}/example/project");
    let (_, payload, _) = remember_with(
        &server,
        &facts(&[
            (UPSTREAM, remote.clone()),
            (ORIGIN, "https://github.com/example/project".to_owned()),
        ]),
    )
    .await;
    assert_eq!(
        payload["project"]["dropped"]["upstream_url"],
        "machine_token"
    );
    assert_eq!(payload["project"]["key"], P_KEY);
    let (_, payload, _) = remember_with(
        &server,
        &facts(&[
            (ORIGIN, remote),
            (ROOT, format!("{LAPTOP_DEV}/notes")),
            (DEV, LAPTOP_DEV.to_owned()),
        ]),
    )
    .await;
    assert_eq!(payload["project"]["dropped"]["origin_url"], "machine_token");
    assert_eq!(payload["project"]["key"], "laptop:notes");

    // A lane is an identifier: a UUID-shaped slug is kept byte for byte, a machine token is dropped.
    let uuid_lane = "9932fd5f-1a85-4237-809b-5e6ae329dda1";
    let (_, payload, _) =
        remember_with(&server, &facts(&[("ME-Lane", uuid_lane.to_owned())])).await;
    assert_eq!(payload["project"]["facts"]["lane"], uuid_lane, "{payload}");
    let (_, payload, _) = remember_with(&server, &facts(&[("ME-Lane", machine_token())])).await;
    assert_eq!(payload["project"]["dropped"]["lane"], "machine_token");
    assert!(payload["project"]["facts"].get("lane").is_none());

    server.stop().await;
    let lowered = host.to_lowercase();
    for (name, bytes) in &store_bytes(&server) {
        for secret in [machine_token(), host.clone(), lowered.clone()] {
            assert!(!holds(bytes, secret.as_bytes()), "{name} holds {secret}");
        }
    }
}

#[tokio::test]
async fn a_recall_quoting_a_token_searches_its_placeholder() {
    let server = TestServer::start().await;
    let token = ghp();
    let id = stored_id(
        &server
            .tool(
                "laptop",
                "remember",
                json!({ "content": format!("deploy key {token}") }),
            )
            .await,
    );
    server.wait_drained().await;
    let reply = server
        .tool(
            "laptop",
            "recall",
            json!({ "query": format!("which {token}") }),
        )
        .await;
    assert!(!reply.is_error, "{reply:?}");
    let found = reply.json()["results"]
        .as_array()
        .unwrap()
        .iter()
        .any(|r| r["id"].as_i64() == Some(id));
    assert!(found, "{reply:?}");
    let bodies = embedder_bodies(&server).await;
    assert!(
        bodies.iter().all(|b| !b.contains(&token)),
        "the embedder saw the token"
    );
    assert!(
        bodies
            .iter()
            .any(|b| b.contains("which [REDACTED:github-pat]")),
        "the embedder saw the placeholder: {bodies:?}"
    );
}

/// A cut inside a long low-entropy word can expose a match the whole word does not hold; the
/// stored reason is settled, so the facade's own scrub never grows it past 512 bytes.
#[tokio::test]
async fn a_stored_reason_stays_within_the_cap() {
    let server = TestServer::start().await;
    let id = stored_id(
        &server
            .tool("laptop", "remember", json!({ "content": "kestrel kept" }))
            .await,
    );
    let reason = format!(
        "{} {}{}",
        " ".repeat(491),
        "Ab3dE5fG7hI9jK1lM2nO",
        "a".repeat(300)
    );
    let reply = server
        .tool("laptop", "forget", json!({ "id": id, "reason": reason }))
        .await;
    assert!(!reply.is_error, "{reply:?}");
    let state = server.engine.explain_fact(id).await.unwrap().state;
    let memory_engine::inspect::FactState::Expired {
        reason: memory_engine::inspect::ExpiredReason::Forgotten { reason, .. },
    } = state
    else {
        panic!("explained as forgotten: {state:?}");
    };
    let reason = reason.unwrap();
    assert!(reason.len() <= 512, "{} bytes: {reason}", reason.len());
}

/// Every text column of every table, the full-text index's included, as `table.column: value`.
fn stored_texts(server: &TestServer) -> Vec<String> {
    let conn = rusqlite::Connection::open(server.db()).unwrap();
    let list = |sql: &str| -> Vec<String> {
        let mut stmt = conn.prepare(sql).unwrap();
        let rows = stmt.query_map([], |r| r.get(0)).unwrap();
        rows.map(Result::unwrap).collect()
    };
    let mut texts = Vec::new();
    for table in list("SELECT name FROM sqlite_master WHERE type = 'table'") {
        for column in list(&format!("SELECT name FROM pragma_table_info('{table}')")) {
            let sql = format!(
                "SELECT CAST(\"{column}\" AS TEXT) FROM \"{table}\"
                  WHERE typeof(\"{column}\") IN ('text', 'blob')"
            );
            let Ok(mut stmt) = conn.prepare(&sql) else {
                continue; // a virtual table's module this connection has not loaded
            };
            let rows = stmt.query_map([], |r| {
                Ok(String::from_utf8_lossy(r.get_ref(0)?.as_bytes()?).into_owned())
            });
            texts.extend(
                rows.unwrap()
                    .map(|v| format!("{table}.{column}: {}", v.unwrap())),
            );
        }
    }
    texts
}

/// #1356: a name of the author denylist reaches neither the store nor, from `remember`, the
/// embedder, whichever tool brought it.
#[tokio::test]
async fn a_listed_name_is_replaced_whichever_tool_brings_it() {
    let name = "orion-internal-codename";
    let mut server = TestServer::start_with_denylist(&[name]).await;
    let text = format!("we deploy {name} on fridays, {name} only");
    let first = server
        .tool("laptop", "remember", json!({ "content": text }))
        .await;
    let second = server
        .tool("laptop", "remember", json!({ "content": text }))
        .await;
    let line = "redacted: 2 (secrets or hidden names replaced in the stored text)";
    for reply in [&first, &second] {
        assert!(reply.body.lines().any(|l| l == line), "{reply:?}");
        assert!(!reply.body.contains(name), "{reply:?}");
    }
    let (first, second) = (stored_id(&first), stored_id(&second));
    assert_ne!(first, second);
    for id in [first, second] {
        assert_eq!(
            server.engine.get_fact(id).await.unwrap().content,
            "we deploy [REDACTED:denylist] on fridays, [REDACTED:denylist] only"
        );
    }
    let counts = memory_engine::read_redaction_counts(&server.db()).unwrap();
    assert_eq!(counts.redacted, 4, "each replacement once");
    server.wait_drained().await;
    let bodies = embedder_bodies(&server).await;
    assert!(!bodies.is_empty());
    for body in bodies {
        assert!(!body.contains(name), "the embedder saw it: {body}");
    }

    // From here the embedder may see it: a query is sent as typed.
    let long = format!("{} {name} trailing words", "r".repeat(500));
    for (id, reason) in [(first, format!("{name} is gone")), (second, long)] {
        let reply = server
            .tool("laptop", "forget", json!({ "id": id, "reason": reason }))
            .await;
        assert!(!reply.is_error, "{reply:?}");
    }
    let found = server
        .tool(
            "laptop",
            "recall",
            json!({ "query": format!("where is {name}") }),
        )
        .await;
    assert!(!found.is_error, "{found:?}");
    for (tool, args) in [
        ("recall", json!({ "query": "kestrel", "project": name })),
        ("set_level", json!({ "id": first, "level": name })),
        ("remember", json!({ "content": "kestrel", "level": name })),
    ] {
        let reply = server.tool("laptop", tool, args).await;
        assert!(reply.is_error, "{tool}: {reply:?}");
    }

    let texts = stored_texts(&server);
    assert!(texts.iter().any(|t| t.contains("[REDACTED:denylist]")));
    for text in &texts {
        assert!(!text.contains(name), "{text}");
        assert!(!text.contains("orion-"), "a piece of it: {text}");
    }
    server.stop().await;
    for (file, bytes) in &store_bytes(&server) {
        assert!(!holds(bytes, name.as_bytes()), "{file}");
    }
}

/// The count tells what the built-in rules replaced too, without a list; a text that lost nothing
/// has no such line.
#[tokio::test]
async fn remember_counts_what_it_replaced_and_says_nothing_otherwise() {
    let server = TestServer::start().await;
    let reply = server
        .tool(
            "laptop",
            "remember",
            json!({ "content": format!("the key is {}", ghp()) }),
        )
        .await;
    assert!(reply.body.contains("\nredacted: 1 ("), "{reply:?}");
    let reply = server
        .tool("laptop", "remember", json!({ "content": "kestrel kept" }))
        .await;
    assert!(!reply.body.contains("redacted:"), "{reply:?}");
}

/// The list never changes what a call record is found by: its machine, its call ID, its tool and
/// the paths a re-filing replays.
#[tokio::test]
async fn a_call_record_keeps_its_identifiers_under_any_list() {
    let mut server =
        TestServer::start_with_denylist(&["laptop", "remember", "project", "user"]).await;
    let headers: [(&str, &[u8]); 2] = [
        (ROOT, b"/home/alice/perso/dev/project"),
        (DEV, LAPTOP_DEV.as_bytes()),
    ];
    let id = stored_id(
        &server
            .tool_with(
                "laptop",
                &headers,
                "remember",
                json!({ "content": "kestrel" }),
            )
            .await,
    );
    let moved = server
        .tool_with(
            "laptop",
            &headers,
            "set_level",
            json!({ "id": id, "level": "user" }),
        )
        .await;
    assert!(!moved.is_error, "{moved:?}");
    let records = server.records();
    let (_, remembered, _) = &records[0];
    assert_eq!(remembered["machine"], "laptop");
    assert_eq!(remembered["tool"], "remember");
    assert_eq!(remembered["level"], "project");
    let (_, refiled, _) = records.last().unwrap();
    for member in ["from", "to"] {
        let path = refiled[member].as_str().unwrap();
        assert!(path.starts_with("user:alice"), "{refiled}");
    }

    // The machine's own ID is on the list, and a piece of the next call's cannot be guessed: the
    // list takes the call just made.
    let call = remembered["call"].as_str().unwrap().to_owned();
    server
        .restart_with_denylist(Some(vec!["laptop".to_owned(), call[..4].to_owned()]))
        .await;
    let again = server
        .engine
        .ingest(&record_like(remembered))
        .await
        .unwrap();
    let payload: String = rusqlite::Connection::open(server.db())
        .unwrap()
        .query_row("SELECT payload FROM events WHERE id = ?1", [again], |r| {
            r.get(0)
        })
        .unwrap();
    let payload: Value = serde_json::from_str(&payload).unwrap();
    assert_eq!(payload["call"], call.as_str());
    assert_eq!(payload["machine"], "laptop");
    // The captured result of that call still finds its record.
    let result = common::event("post-tool-use-mcp-me-recall", "linked", 0, 1).json(|v| {
        v["tool_response"] = json!([{ "type": "text", "text": format!("call {call}\n{{}}") }]);
    });
    let posted = server.post_event("laptop", &result).await;
    assert!(posted.is(204, Some("stored")), "{posted:?}");
    let linked =
        server.number("SELECT call_event FROM lifecycle_receipts WHERE event_id = 'linked'");
    let record = format!(
        "SELECT COUNT(*) FROM events WHERE id = {linked} AND json_extract(payload, '$.call') = '{call}'"
    );
    assert_eq!(server.number(&record), 1);

    // Without the server's own `project` block these members are content.
    let mut bare = remembered.clone();
    bare.as_object_mut().unwrap().remove("project");
    let event = server.engine.ingest(&record_like(&bare)).await.unwrap();
    let kept: String = rusqlite::Connection::open(server.db())
        .unwrap()
        .query_row(
            "SELECT json_extract(payload, '$.call') FROM events WHERE id = ?1",
            [event],
            |r| r.get(0),
        )
        .unwrap();
    assert!(kept.starts_with("[REDACTED:denylist]"), "{kept}");
}

fn record_like(payload: &Value) -> memory_engine::NewEvent {
    memory_engine::NewEvent {
        timestamp: memory_engine::types::Timestamp::now(),
        event_type: memory_engine::EventType::Interaction,
        payload: payload.clone(),
        source: "mcp".into(),
        session_id: None,
        scope_id: 1,
        origin_node_id: "test-node".into(),
        sequence_id: 1,
        created_at: None,
    }
}
