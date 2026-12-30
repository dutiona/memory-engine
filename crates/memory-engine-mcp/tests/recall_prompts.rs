//! `recall` shows the prompts of past sessions beside the memories (#1339, #1351): at most five,
//! under their own key, from their own table and index, so the memories answer as before.

mod common;

use common::{TestServer, event};
use serde_json::{Value, json};

const KEY: &str = "example.com/example/proj";

/// The headers of a session in the checked-in fixture's repository.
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

async fn stored(server: &TestServer, fixture: &common::Fixture) {
    let posted = server.post_event("laptop", fixture).await;
    assert!(
        posted.is(204, Some("stored")),
        "{}: {posted:?}",
        fixture.id()
    );
}

/// A prompt of `session`, typed `secs` into the client's clock.
async fn prompt(server: &TestServer, id: &str, session: &str, secs: i64, text: &str) {
    let fixture = event("user-prompt-submit", id, secs, 1).json(|v| {
        v["session_id"] = json!(session);
        v["prompt"] = json!(text);
    });
    stored(server, &fixture).await;
}

/// The final message of `session`, which becomes a memory.
async fn answer(server: &TestServer, id: &str, session: &str, secs: i64, text: &str) {
    let fixture = event("stop", id, secs, 1).json(|v| {
        v["session_id"] = json!(session);
        v["last_assistant_message"] = json!(text);
    });
    stored(server, &fixture).await;
}

async fn end(server: &TestServer, id: &str, session: &str, secs: i64) {
    let fixture = event("session-end", id, secs, 1).json(|v| v["session_id"] = json!(session));
    stored(server, &fixture).await;
}

/// `recall` from `machine`, in the fixture's project when `inside`.
async fn recall(server: &TestServer, machine: &str, inside: bool, args: Value) -> Value {
    let facts = if inside { project() } else { Vec::new() };
    let borrowed: Vec<(&str, &[u8])> = facts.iter().map(|(n, v)| (*n, v.as_slice())).collect();
    let reply = server.tool_with(machine, &borrowed, "recall", args).await;
    assert!(!reply.is_error, "{reply:?}");
    reply.json()
}

fn contents(list: &Value) -> Vec<&str> {
    list.as_array()
        .map(|items| {
            items
                .iter()
                .map(|item| item["content"].as_str().unwrap())
                .collect()
        })
        .unwrap_or_default()
}

/// One ended session that asked about the kestrel and was answered, and one that is still open.
async fn two_sessions(server: &TestServer) {
    prompt(
        server,
        "a",
        "ended",
        0,
        "why does the kestrel nest in the tower",
    )
    .await;
    answer(
        server,
        "b",
        "ended",
        10,
        "the kestrel nests in the tower for the wind",
    )
    .await;
    end(server, "c", "ended", 20).await;
    prompt(
        server,
        "d",
        "open",
        30,
        "where does the kestrel hunt at dusk",
    )
    .await;
}

#[tokio::test]
async fn prompts_come_beside_the_memories() {
    let server = TestServer::start_without_embedder().await;
    two_sessions(&server).await;

    let found = recall(&server, "laptop", true, json!({ "query": "kestrel" })).await;
    assert_eq!(
        contents(&found["results"]),
        ["the kestrel nests in the tower for the wind"]
    );
    // The ended session's prompt; not the one of the session still open on this machine.
    let prompts = found["prompts"].as_array().unwrap();
    assert_eq!(
        contents(&found["prompts"]),
        ["why does the kestrel nest in the tower"]
    );
    let shown = &prompts[0];
    let id = shown["id"].as_i64().unwrap();
    assert!(id < 0, "{shown}");
    assert_eq!(shown["kind"], "prompt");
    assert_eq!(shown["scope"], KEY);
    assert_eq!(shown["machine"], "laptop");
    assert_eq!(shown["date"], common::at(0));
    assert!(shown.get("truncated").is_none(), "{shown}");

    // The call record keeps the prompts apart from the memories.
    let record = server.records().pop().unwrap().1;
    assert_eq!(record["prompts"][0]["id"], id);
    assert_eq!(record["prompts"][0]["rank"], 1);
    assert_eq!(record["prompts"][0]["fts"]["rank"], 1);
    assert!(record["prompts"][0]["vec"].is_null(), "{record}");
    assert_eq!(record["prompts"][0]["bytes"], 38);
    assert_eq!(record["fact_ids"].as_array().unwrap().len(), 1);
    assert_eq!(record["results"].as_array().unwrap().len(), 1);

    // No key when no prompt is found.
    let none = recall(&server, "laptop", true, json!({ "query": "wind" })).await;
    assert!(none.get("prompts").is_none(), "{none}");
    assert_eq!(contents(&none["results"]).len(), 1);

    // The session that is open on the laptop is not open on the desktop.
    let elsewhere = recall(&server, "desktop", true, json!({ "query": "kestrel" })).await;
    assert_eq!(
        contents(&elsewhere["prompts"]),
        [
            "where does the kestrel hunt at dusk",
            "why does the kestrel nest in the tower"
        ]
    );

    // Outside the project no prompt of it comes, unless `project` names it.
    let outside = recall(&server, "laptop", false, json!({ "query": "kestrel" })).await;
    assert!(outside.get("prompts").is_none(), "{outside}");
    let named = recall(
        &server,
        "laptop",
        false,
        json!({ "query": "kestrel", "project": KEY }),
    )
    .await;
    assert_eq!(
        contents(&named["prompts"]),
        ["why does the kestrel nest in the tower"]
    );
    assert_eq!(
        named["prompts"][0]["scope"], KEY,
        "a prompt stays in its project"
    );
}

#[tokio::test]
async fn a_prompt_is_read_by_its_id_or_not_found() {
    let server = TestServer::start_without_embedder().await;
    two_sessions(&server).await;
    let long = format!(
        "explain the kestrel survey {}",
        "and its method ".repeat(200)
    );
    prompt(&server, "e", "ended-too", 40, &long).await;
    end(&server, "f", "ended-too", 50).await;

    let found = recall(&server, "laptop", true, json!({ "query": "survey" })).await;
    let shown = &found["prompts"][0];
    let id = shown["id"].as_i64().unwrap();
    // Cut to 1,000 bytes, with the call that reads it whole.
    assert_eq!(shown["truncated"]["size"], long.trim().len());
    assert_eq!(shown["truncated"]["to"], 1_000);
    assert_eq!(shown["truncated"]["recall"], json!({ "id": id }));

    let read = recall(&server, "laptop", true, json!({ "id": id })).await;
    assert_eq!(contents(&read["prompts"]), [long.trim()]);
    assert!(read.get("results").is_none(), "{read}");
    let record = server.records().pop().unwrap().1;
    assert_eq!(record["prompt_ids"], json!([id]));
    assert_eq!(record["fact_ids"], json!([]));

    // What a search could not return is not found: the open session's prompt, a prompt read
    // from outside its project, and a number that names none.
    let facts = project();
    let borrowed: Vec<(&str, &[u8])> = facts.iter().map(|(n, v)| (*n, v.as_slice())).collect();
    let open: i64 = rusqlite::Connection::open(server.db())
        .unwrap()
        .query_row(
            "SELECT -event_id FROM prompts WHERE session_id = 'open'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    for (inside, id) in [(true, open), (false, id), (true, -9_999)] {
        let facts: &[(&str, &[u8])] = if inside { &borrowed } else { &[] };
        let reply = server
            .tool_with("laptop", facts, "recall", json!({ "id": id }))
            .await;
        assert_eq!(reply.body, "not found", "{id}");
    }
}

/// The memories' answer is the same bytes with and without prompts nearer to the query than
/// any memory, and so is a session start.
#[tokio::test]
async fn memories_answer_as_before() {
    let server = TestServer::start_without_embedder().await;
    for n in 0..12 {
        let session = format!("answered-{n}");
        answer(
            &server,
            &format!("m{n}"),
            &session,
            n,
            &format!("the kestrel was seen {n} times over the north cliff this week"),
        )
        .await;
        end(&server, &format!("n{n}"), &session, n + 1).await;
    }
    let start = event("session-start-startup", "start", 5_000, 1)
        .json(|v| v["session_id"] = json!("a-new-session"));
    let before = recall(&server, "laptop", true, json!({ "query": "kestrel" })).await;
    let block_before = server.read_context("laptop", &start, None).await;
    assert_eq!(contents(&before["results"]).len(), 10);
    assert!(before.get("prompts").is_none());

    for n in 0..1_000 {
        let session = format!("asking-{}", n / 50);
        prompt(
            &server,
            &format!("p{n}"),
            &session,
            100 + n,
            &format!("count the kestrel pairs again, run {n}"),
        )
        .await;
    }
    for n in 0..20 {
        end(&server, &format!("q{n}"), &format!("asking-{n}"), 2_000 + n).await;
    }
    let after = recall(&server, "laptop", true, json!({ "query": "kestrel" })).await;
    assert_eq!(after["prompts"].as_array().unwrap().len(), 5);
    assert_eq!(
        serde_json::to_string(&after["results"]).unwrap(),
        serde_json::to_string(&before["results"]).unwrap()
    );
    assert_eq!(after["search"], before["search"]);
    let again = event("session-start-startup", "start-again", 6_000, 1)
        .json(|v| v["session_id"] = json!("another-new-session"));
    let block_after = server.read_context("laptop", &again, None).await;
    assert_eq!(block_after.block(), block_before.block());
    assert!(
        block_before
            .block()
            .is_some_and(|block| block.contains("kestrel"))
    );
}

/// #1371 with #1351: a listed name never appears in a prompt that `recall` answers, a prompt
/// stored before the name was listed included. The stored row keeps the name: the answer is
/// redacted again with the list as it is when `recall` answers.
#[tokio::test]
async fn a_listed_name_is_not_shown_in_a_prompt_stored_before_it_was_listed() {
    let mut server = TestServer::start_with_denylist(&[]).await;
    prompt(
        &server,
        "a",
        "before",
        0,
        "ask merlincorp why the kestrel survey is late",
    )
    .await;
    end(&server, "b", "before", 10).await;
    let found = recall(&server, "laptop", true, json!({ "query": "kestrel" })).await;
    assert_eq!(
        contents(&found["prompts"]),
        ["ask merlincorp why the kestrel survey is late"]
    );
    let id = found["prompts"][0]["id"].as_i64().unwrap();

    server
        .restart_with_denylist(Some(vec!["merlincorp".to_owned()]))
        .await;
    prompt(
        &server,
        "c",
        "after",
        20,
        "tell merlincorp the kestrel count is done",
    )
    .await;
    end(&server, "d", "after", 30).await;

    let found = recall(&server, "laptop", true, json!({ "query": "kestrel" })).await;
    let mut shown = contents(&found["prompts"]);
    shown.sort_unstable();
    assert_eq!(
        shown,
        [
            "ask [REDACTED:denylist] why the kestrel survey is late",
            "tell [REDACTED:denylist] the kestrel count is done",
        ]
    );
    assert!(!found.to_string().contains("merlincorp"), "{found}");
    let read = recall(&server, "laptop", true, json!({ "id": id })).await;
    assert_eq!(
        contents(&read["prompts"]),
        ["ask [REDACTED:denylist] why the kestrel survey is late"]
    );
    // The row stored before the name was listed still holds it: only the answer is redacted.
    let stored: i64 = rusqlite::Connection::open(server.db())
        .unwrap()
        .query_row(
            "SELECT COUNT(*) FROM prompts WHERE content LIKE '%merlincorp%'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(stored, 1);
}

/// #1386: the drain gives a kept prompt its vector under the identity `recall` asks with, so a
/// query that shares no word with the prompt finds it. Without an embedder the same query finds
/// nothing: the find is the vector's.
#[tokio::test]
async fn a_prompt_the_drain_embedded_is_found_by_its_vector() {
    let text = "why does the kestrel nest in the tower";
    let query = json!({ "query": "osprey migration route" });

    let wordless = TestServer::start_without_embedder().await;
    prompt(&wordless, "a", "ended", 0, text).await;
    end(&wordless, "b", "ended", 10).await;
    let found = recall(&wordless, "laptop", true, query.clone()).await;
    assert!(found.get("prompts").is_none(), "{found}");

    let server = TestServer::start().await;
    prompt(&server, "a", "ended", 0, text).await;
    end(&server, "b", "ended", 10).await;
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    loop {
        let status = server.engine.prompt_queue_status().await.unwrap();
        if status.kept == 1 && status.waiting == 0 {
            break;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "the prompt got no vector in 10 s: {status:?}"
        );
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    let found = recall(&server, "laptop", true, query).await;
    assert_eq!(contents(&found["prompts"]), [text], "{found}");
}

/// #1411: asked by a ticket's number, the project's prompts that name the ticket lead, the one
/// that says the most about it first; a session still open on the calling machine shows none.
#[tokio::test]
async fn prompts_that_name_the_ticket_lead() {
    let server = TestServer::start().await;
    for n in 0..10 {
        // A prompt of fewer than a handful of its own words is not kept.
        let text = format!("please check the state of #1234 at step{n} once more today");
        prompt(&server, &format!("short{n}"), "ended", 10 + n, &text).await;
    }
    // Over the 1,000 bytes a prompt is cut to, with the ticket at its end.
    let words: Vec<String> = (0..200).map(|i| format!("lorem{i}")).collect();
    let long = format!(
        "here is what I want: {} and all of it for #1234",
        words.join(" ")
    );
    assert!(long.len() > 1_000);
    prompt(&server, "long", "ended", 20, &long).await;
    end(&server, "end", "ended", 30).await;
    let open = "what about #1234 now, is it ready for the review we planned today";
    prompt(&server, "open", "still-open", 40, open).await;

    let found = recall(&server, "laptop", true, json!({ "query": "#1234" })).await;

    let shown = contents(&found["prompts"]);
    assert_eq!(shown.len(), 5, "{shown:?}");
    assert!(
        long.ends_with(shown[0]),
        "the passage holds the ticket: {}",
        shown[0]
    );
    assert!(shown[0].len() < long.len());
    assert!(shown.iter().all(|text| text.contains("#1234")), "{shown:?}");
    assert!(!shown.contains(&open), "{shown:?}");
    let record = server.records().last().unwrap().1.clone();
    assert_eq!(
        record["settings"]["lead"]["prompts"],
        json!({ "read": 11, "named": 5 })
    );
    let entries = record["prompts"].as_array().unwrap();
    assert_eq!(entries.len(), 5);
    assert!(
        entries.iter().all(|entry| entry["lead"] == true),
        "{entries:?}"
    );
    // Today's search gives five of the eleven: a leading prompt that it did not rank has no
    // score of it in the record, and one that it ranked keeps its own.
    let unranked = |entry: &&Value| entry["fts"].is_null() && entry["vec"].is_null();
    assert!(entries.iter().any(|entry| unranked(&entry)), "{entries:?}");
    assert!(
        entries
            .iter()
            .all(|entry| entry["score"].is_null() == unranked(&entry)),
        "{entries:?}"
    );
}

/// #1411: a leading prompt is shown under the rules of every prompt: a name listed since it was
/// stored is redacted, and a forgotten one does not come.
#[tokio::test]
async fn a_leading_prompt_is_redacted_and_forgotten_as_any_other() {
    let mut server = TestServer::start_with_denylist(&[]).await;
    let named = "ask merlincorp whether #1234 may be closed before the survey ends";
    prompt(&server, "a", "before", 0, named).await;
    let other = "remind me what was decided about #1234 during the last review";
    prompt(&server, "b", "before", 5, other).await;
    end(&server, "c", "before", 10).await;
    server
        .restart_with_denylist(Some(vec!["merlincorp".to_owned()]))
        .await;

    let found = recall(&server, "laptop", true, json!({ "query": "#1234" })).await;
    let mut shown = contents(&found["prompts"]);
    shown.sort_unstable();
    assert_eq!(
        shown,
        [
            "ask [REDACTED:denylist] whether #1234 may be closed before the survey ends",
            other,
        ]
    );

    let id = found["prompts"]
        .as_array()
        .unwrap()
        .iter()
        .find(|p| p["content"] == other)
        .unwrap()["id"]
        .as_i64()
        .unwrap();
    let forget = json!({ "id": id, "reason": "asked by the test" });
    let borrowed = project();
    let facts: Vec<(&str, &[u8])> = borrowed.iter().map(|(n, v)| (*n, v.as_slice())).collect();
    let reply = server.tool_with("laptop", &facts, "forget", forget).await;
    assert!(!reply.is_error, "{reply:?}");
    let found = recall(&server, "laptop", true, json!({ "query": "#1234" })).await;
    assert_eq!(contents(&found["prompts"]).len(), 1, "{found}");
    assert!(!found.to_string().contains("last review"), "{found}");
}
