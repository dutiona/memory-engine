//! A `recall` whose query names a ticket of the caller's project (#1411, ADR-0020 as amended).

mod common;

use common::TestServer;
use serde_json::{Value, json};

/// A session of the project `github.com/example/project`.
const PROJECT: &[(&str, &[u8])] = &[
    ("ME-Project-Root", b"/home/alice/dev/project"),
    ("ME-Project-Dev-Root", b"/home/alice/dev"),
    (
        "ME-Project-Upstream-Url",
        b"https://github.com/example/project.git",
    ),
];

/// The settings of the last `recall` the server recorded.
fn last_settings(server: &TestServer) -> Value {
    server.records().last().unwrap().1["settings"].clone()
}

#[tokio::test]
async fn a_query_that_names_a_ticket_of_the_project_is_logged_as_such() {
    let server = TestServer::start_without_embedder().await;

    let ask = json!({ "query": "#1234" });
    server.tool_with("laptop", PROJECT, "recall", ask).await;
    assert_eq!(last_settings(&server)["lead"]["policy"], 1);

    // A bare number and a word are no reference.
    for query in ["1234", "kestrel"] {
        let ask = json!({ "query": query });
        server.tool_with("laptop", PROJECT, "recall", ask).await;
        let settings = last_settings(&server);
        assert!(settings.get("lead").is_none(), "{query}: {settings}");
    }
    // Outside a project there is no ticket of the project.
    let ask = json!({ "query": "#1234" });
    server.tool("laptop", "recall", ask).await;
    let settings = last_settings(&server);
    assert!(settings.get("lead").is_none(), "{settings}");
}

/// The project's Home, and another project's.
const HOME: &str = "user:alice/project:github.com%2Fexample%2Fproject";
const OTHER_HOME: &str = "user:alice/project:github.com%2Fexample%2Fother";

fn final_message() -> Value {
    json!({ "capture": "final_message" })
}

/// `n` distinct words that no query of these tests holds.
fn filler(n: usize) -> String {
    (0..n)
        .map(|i| format!("lorem{i}"))
        .collect::<Vec<_>>()
        .join(" ")
}

/// The results of a `recall` of `query` made in the project, and the record of the call.
async fn asked(server: &TestServer, query: &str) -> (Vec<Value>, Value) {
    let ask = json!({ "query": query });
    let reply = server.tool_with("laptop", PROJECT, "recall", ask).await;
    assert!(!reply.is_error, "{reply:?}");
    let results = reply.json()["results"].as_array().unwrap().clone();
    (results, server.records().last().unwrap().1.clone())
}

fn ids(results: &[Value]) -> Vec<i64> {
    results.iter().map(|r| r["id"].as_i64().unwrap()).collect()
}

#[tokio::test]
async fn a_buried_decision_leads() {
    let server = TestServer::start_without_embedder().await;
    for n in 0..12 {
        let line = format!("status of #1234: step{n} done");
        server.seed(Some(HOME), &line, final_message()).await;
    }
    let decision = format!("{} so #1234 is decided this way", filler(60));
    let decision = server.seed(Some(HOME), &decision, final_message()).await;
    let roll_up = format!(
        "{} for #1234 #2001 #2002 #2003 #2004 #2005 #2006 #2007",
        filler(60).replace("lorem", "ipsum")
    );
    server.seed(Some(HOME), &roll_up, final_message()).await;
    let summary = json!({ "capture": "compaction_summary" });
    server
        .seed(
            Some(HOME),
            "a summary that names #1234 among other work",
            summary,
        )
        .await;
    let ruling = "Ruling on #1234: keep the old format until the next release";
    let ruling = server.seed(Some(HOME), ruling, json!({})).await;

    let (results, record) = asked(&server, "#1234").await;

    // What was kept on purpose, then the text that says the most about this one ticket: today
    // the twelve one-line statuses fill the ten places.
    assert_eq!(ids(&results)[..2], [ruling, decision]);
    assert_eq!(results.len(), 10);
    let lead = &record["settings"]["lead"];
    assert_eq!(lead["policy"], 1);
    assert_eq!(lead["read"], 16, "every text that holds the number");
    assert_eq!(lead["named"], 10);
    let log = record["results"].as_array().unwrap();
    assert!(log.iter().all(|entry| entry["lead"] == true), "{log:?}");
    // Today's search ranks the short lines and not the decision: it leads with no score of it.
    let entry = log.iter().find(|entry| entry["id"] == decision).unwrap();
    assert!(
        entry["fused"].is_null() && entry["fts"].is_null(),
        "{entry}"
    );
    assert!(
        log.iter().any(|entry| entry["fused"].is_number()),
        "{log:?}"
    );
}

#[tokio::test]
async fn another_ticket_of_that_number_does_not_lead() {
    let server = TestServer::start_without_embedder().await;
    for other in [
        "other/proj#1234 was merged upstream",
        "#12345 is another ticket",
        "the read took 1234 ms",
    ] {
        server.seed(Some(HOME), other, json!({})).await;
    }
    let long = format!("{} about #1234", filler(60));
    server.seed(Some("user:alice"), &long, json!({})).await;
    server.seed(Some(OTHER_HOME), &long, json!({})).await;
    let own = server.seed(Some(HOME), "fixed in #1234", json!({})).await;

    let (results, record) = asked(&server, "#1234").await;

    assert_eq!(ids(&results)[0], own);
    assert_eq!(record["settings"]["lead"]["named"], 1);
    let leading: Vec<&Value> = record["results"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|entry| entry["lead"] == true)
        .collect();
    assert_eq!(leading.len(), 1, "{leading:?}");
    assert_eq!(leading[0]["id"], own);
}

#[tokio::test]
async fn a_sentence_keeps_five_places() {
    let server = TestServer::start_without_embedder().await;
    for n in 0..12 {
        let note = format!("note{n} on #1234");
        server.seed(Some(HOME), &note, json!({})).await;
    }
    for n in 0..8 {
        let kestrel = format!("see why the kestrel does nest on cliff{n}");
        server.seed(Some(HOME), &kestrel, json!({})).await;
    }

    let (results, record) = asked(&server, "why does the kestrel nest, see #1234").await;

    let texts: Vec<&str> = results
        .iter()
        .map(|r| r["content"].as_str().unwrap())
        .collect();
    assert_eq!(texts.len(), 10);
    assert!(texts[..5].iter().all(|t| t.contains("#1234")), "{texts:?}");
    assert!(
        texts[5..].iter().all(|t| t.contains("kestrel")),
        "{texts:?}"
    );
    assert_eq!(record["settings"]["lead"]["named"], 5);
}

#[tokio::test]
async fn copies_of_a_leading_text_take_one_place() {
    let server = TestServer::start_without_embedder().await;
    let first = server.seed(Some(HOME), "Fixed in #1234", json!({})).await;
    let copy = server.seed(Some(HOME), "fixed  in #1234", json!({})).await;
    let other = server.seed(Some(HOME), "see #1234 later", json!({})).await;

    let (results, record) = asked(&server, "#1234").await;

    assert_eq!(results.len(), 2, "{results:?}");
    let mut shown = ids(&results);
    shown.sort_unstable();
    assert!(shown.contains(&other));
    assert!(shown.contains(&first) != shown.contains(&copy), "{shown:?}");
    assert_eq!(record["settings"]["lead"]["named"], 2, "texts, not copies");
}

/// The copy an answer shows is chosen by the rule of every answer (a remembered copy before a
/// captured one), which is not the order of the lead: whichever is shown is marked as leading
/// and shows the ticket.
#[tokio::test]
async fn the_copy_shown_of_a_leading_text_is_marked() {
    let server = TestServer::start_without_embedder().await;
    let text = format!("{} and so it was decided in #1234 at last", filler(600));
    let imported = json!({ "session_id": "an-imported-session" });
    let note = server.seed(Some(HOME), &text, imported).await;
    let said = text.replace("decided in", "decided  in");
    server.seed(Some(HOME), &said, final_message()).await;

    let (results, record) = asked(&server, "why was it decided, see #1234").await;

    assert_eq!(
        ids(&results),
        [note],
        "the remembered copy stands for the text"
    );
    assert!(results[0]["content"].as_str().unwrap().contains("#1234"));
    let entry = record["results"]
        .as_array()
        .unwrap()
        .iter()
        .find(|entry| entry["id"] == note)
        .unwrap();
    assert_eq!(entry["lead"], true, "{entry}");
}

#[tokio::test]
async fn the_passage_shows_the_ticket_asked() {
    let server = TestServer::start_without_embedder().await;
    let text = format!(
        "why does the kestrel nest here. {} and so it was decided in #1234 at last",
        filler(600)
    );
    assert!(text.len() > 3_000);
    server.seed(Some(HOME), &text, json!({})).await;

    let (results, _) = asked(&server, "why does the kestrel nest, see #1234").await;

    let shown = results[0]["content"].as_str().unwrap();
    assert!(shown.len() < text.len());
    assert!(shown.contains("#1234"), "{}", &shown[..80]);
}

#[tokio::test]
async fn outside_a_project_nothing_leads() {
    let server = TestServer::start_without_embedder().await;
    server
        .seed(Some("unscoped:laptop"), "fixed in #1234", json!({}))
        .await;

    let ask = json!({ "query": "#1234" });
    let reply = server.tool("laptop", "recall", ask).await;

    assert_eq!(reply.json()["results"].as_array().unwrap().len(), 1);
    let record = server.records().last().unwrap().1.clone();
    assert!(record["settings"].get("lead").is_none(), "{record}");
    let log = record["results"].as_array().unwrap();
    assert!(log.iter().all(|entry| entry.get("lead").is_none()));
}

#[tokio::test]
async fn a_query_without_a_reference_is_answered_as_before() {
    let server = TestServer::start_without_embedder().await;
    let kestrel = server
        .seed(Some(HOME), "the kestrel nests on the cliff", json!({}))
        .await;
    server.seed(Some(HOME), "fixed in #1234", json!({})).await;

    let (results, record) = asked(&server, "kestrel").await;

    assert_eq!(ids(&results), [kestrel]);
    assert!(record["settings"].get("lead").is_none(), "{record}");
    // The record's settings hold what they held before, and nothing more.
    let mut keys: Vec<&String> = record["settings"].as_object().unwrap().keys().collect();
    keys.sort_unstable();
    assert_eq!(
        keys,
        ["caps", "degraded", "embedding_space", "fusion", "mode"]
    );
    assert_eq!(record["results"].as_array().unwrap().len(), 1);
    let log = record["results"].as_array().unwrap();
    assert!(log.iter().all(|entry| entry.get("lead").is_none()));
}
