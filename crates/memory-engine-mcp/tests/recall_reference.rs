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
    assert_eq!(last_settings(&server)["lead"], json!({ "policy": 1 }));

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
