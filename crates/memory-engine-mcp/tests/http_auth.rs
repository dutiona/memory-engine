//! The Bearer layer in front of `/mcp` (ADR-0020 §3, §4), driven over real HTTP.

mod common;

use common::{TestServer, initialize_params, jsonrpc, token};
use reqwest::header::{AUTHORIZATION, HOST, TRANSFER_ENCODING, WWW_AUTHENTICATE};
use reqwest::{Method, StatusCode, Version};
use serde_json::{Value, json};

/// The `Authorization` values a refused request carries: `None` sends no header.
fn refused_credentials() -> Vec<Vec<String>> {
    let laptop = token("laptop");
    vec![
        vec![],
        vec!["Bearer not-a-token".to_owned()],
        vec![format!("bearer {laptop}")],
        vec![format!("Bearer {}", token("stranger"))],
        vec![format!("Bearer {laptop}"), format!("Bearer {laptop}")],
        vec![
            format!("Bearer {laptop}"),
            format!("Bearer {}", token("desktop")),
        ],
    ]
}

fn remember_call() -> Value {
    json!({ "name": "remember", "arguments": { "content": "refused" } })
}

#[tokio::test(flavor = "multi_thread")]
async fn refuses_every_request_without_a_valid_token() {
    let server = TestServer::start().await;
    let requests: Vec<(Method, &str, Option<Value>)> = vec![
        (
            Method::POST,
            "/mcp",
            Some(jsonrpc("initialize", &initialize_params())),
        ),
        (
            Method::POST,
            "/mcp",
            Some(jsonrpc("tools/list", &json!({}))),
        ),
        (
            Method::POST,
            "/mcp",
            Some(jsonrpc("tools/call", &remember_call())),
        ),
        (Method::GET, "/mcp", None),
        (Method::DELETE, "/mcp", None),
        (Method::GET, "/", None),
        (Method::POST, "/lifecycle/events", Some(json!({}))),
        (Method::POST, "/lifecycle/context", Some(json!({}))),
        (Method::POST, "/lifecycle/memory-files", Some(json!({}))),
        (Method::POST, "/backfill/uploads", Some(json!({}))),
    ];
    for credentials in refused_credentials() {
        for (method, path, body) in &requests {
            let mut request = server.request(method.clone(), path);
            for value in &credentials {
                request = request.header(AUTHORIZATION, value);
            }
            if let Some(body) = body {
                request = request.json(body);
            }
            let response = request.send().await.unwrap();
            assert_eq!(
                response.status(),
                401,
                "{method} {path} with {credentials:?}"
            );
            assert_eq!(response.headers()[WWW_AUTHENTICATE], "Bearer");
        }
    }
    assert_eq!(server.fact_count().await, 0);
    assert!(
        server
            .embedder
            .received_requests()
            .await
            .unwrap()
            .is_empty()
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_valid_token_is_served_statelessly() {
    let server = TestServer::start().await;

    // The very first request is a tool call: no initialize, no session.
    let response = server
        .rpc(
            Some("laptop"),
            "tools/call",
            &json!({ "name": "recall", "arguments": { "query": "anything" } }),
        )
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    assert!(
        response.headers()["content-type"]
            .to_str()
            .unwrap()
            .starts_with("application/json")
    );
    assert!(response.headers().get("mcp-session-id").is_none());
    let body: Value = response.json().await.unwrap();
    assert!(body["result"]["content"][0]["text"].is_string(), "{body}");

    let response = server
        .rpc(Some("desktop"), "tools/list", &json!({}))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    let body: Value = response.json().await.unwrap();
    let tools = body["result"]["tools"].as_array().unwrap();
    assert!(tools.iter().any(|t| t["name"] == "remember"));

    let response = server
        .rpc(Some("laptop"), "initialize", &initialize_params())
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    let body: Value = response.json().await.unwrap();
    assert_eq!(body["result"]["serverInfo"]["name"], "memory-engine-mcp");

    let response = server
        .rpc(Some("laptop"), "tools/list", &json!({}))
        .header("mcp-session-id", "stale-session")
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
}

#[tokio::test(flavor = "multi_thread")]
async fn get_and_delete_answer_405_with_a_token() {
    let server = TestServer::start().await;
    for method in [Method::GET, Method::DELETE] {
        let response = server
            .request(method.clone(), "/mcp")
            .bearer_auth(token("laptop"))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), 405, "{method}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn unknown_path_is_404_with_a_token() {
    let server = TestServer::start().await;
    let response = server
        .request(Method::GET, "/")
        .bearer_auth(token("laptop"))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 404);
}

async fn status_for_host(server: &TestServer, machine: Option<&str>, host: &str) -> u16 {
    server
        .rpc(machine, "tools/list", &json!({}))
        .header(HOST, host)
        .send()
        .await
        .unwrap()
        .status()
        .as_u16()
}

#[tokio::test(flavor = "multi_thread")]
async fn the_host_check_runs_after_authentication() {
    let server = TestServer::start().await;
    assert_eq!(
        status_for_host(&server, Some("laptop"), "other.example").await,
        403
    );
    assert_eq!(status_for_host(&server, None, "other.example").await, 401);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_configured_host_is_served() {
    let server = TestServer::start_with_hosts(&["memory.example"]).await;
    for host in ["memory.example", "memory.example:8443", "127.0.0.1"] {
        assert_eq!(
            status_for_host(&server, Some("laptop"), host).await,
            200,
            "{host}"
        );
    }
    assert_eq!(
        status_for_host(&server, Some("laptop"), "other.example").await,
        403
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn no_configured_host_admits_only_loopback() {
    let server = TestServer::start().await;
    assert_eq!(
        status_for_host(&server, Some("laptop"), "memory.example").await,
        403
    );
    assert_eq!(
        status_for_host(&server, Some("laptop"), "127.0.0.1").await,
        200
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_remembered_fact_records_the_calling_machine() {
    let server = TestServer::start().await;
    for machine in ["laptop", "desktop"] {
        let reply = server
            .tool(
                machine,
                "remember",
                json!({ "content": format!("from the {machine}") }),
            )
            .await;
        assert!(!reply.is_error, "{reply:?}");
        let id: i64 = reply.body.split(' ').nth(1).unwrap().parse().unwrap();
        let fact = server.engine.get_fact(id).await.unwrap();
        assert_eq!(fact.metadata, json!({ "machine": machine }));
    }

    // The client cannot name the machine: metadata is not an argument.
    let refused = server
        .tool(
            "laptop",
            "remember",
            json!({ "content": "forged", "metadata": { "machine": "forged" } }),
        )
        .await;
    assert!(
        refused.is_error && refused.body.contains("metadata"),
        "{refused:?}"
    );
    assert_eq!(server.fact_count().await, 2);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_client_of_any_protocol_version_gets_an_initialize_answer() {
    let server = TestServer::start().await;
    // Real clients offer the newest version they know, ahead of or behind the server's.
    for version in [
        "2024-11-05",
        "2025-03-26",
        "2025-06-18",
        "2025-11-25",
        "2099-01-01",
    ] {
        let mut params = initialize_params();
        params["protocolVersion"] = json!(version);
        let response = server
            .rpc(Some("laptop"), "initialize", &params)
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), 200, "{version}");
        let body: Value = response.json().await.unwrap();
        assert_eq!(
            body["result"]["serverInfo"]["name"], "memory-engine-mcp",
            "{version}: {body}"
        );
        // The server pins one version and answers it to every client, newer or older.
        assert_eq!(
            body["result"]["protocolVersion"], "2025-06-18",
            "{version}: {body}"
        );
        assert_eq!(
            body["result"]["capabilities"]["tools"]["listChanged"],
            false
        );
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn mcp_post_body_limit() {
    let server = TestServer::start().await;
    let message = jsonrpc("tools/list", &json!({})).to_string();
    let post = |size| {
        // Whitespace changes the wire size while keeping the same JSON-RPC call.
        let mut body = message.as_bytes().to_vec();
        body.resize(size, b' ');
        server
            .request(Method::POST, "/mcp")
            .version(Version::HTTP_11)
            .bearer_auth(token("laptop"))
            .body(body)
    };

    for size in [8_388_607, 8_388_608] {
        let response = post(size).send().await.unwrap();
        assert_eq!(response.status(), StatusCode::OK, "{size} bytes");
        let body: Value = response.json().await.unwrap();
        assert!(body["result"]["tools"].is_array(), "{body}");
    }

    for (framing, request) in [
        ("Content-Length", post(8_388_609)),
        (
            "chunked",
            post(8_388_609).header(TRANSFER_ENCODING, "chunked"),
        ),
    ] {
        let response = request.send().await.unwrap();
        assert_eq!(
            response.status(),
            StatusCode::PAYLOAD_TOO_LARGE,
            "{framing}"
        );
        let body = response.text().await.unwrap();
        assert!(
            body.contains("request body") && body.contains("exceeds"),
            "{framing}: {body}"
        );
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_malformed_body_is_a_client_error() {
    let server = TestServer::start().await;
    let post = |body: String| {
        server
            .request(Method::POST, "/mcp")
            .bearer_auth(token("laptop"))
            .body(body)
    };
    // The same headers carry a valid request, so the refusal below is the body's.
    let control = post(jsonrpc("tools/list", &json!({})).to_string());
    assert_eq!(control.send().await.unwrap().status(), 200);
    let response = post("{not json".to_owned()).send().await.unwrap();
    assert!(response.status().is_client_error(), "{}", response.status());
    assert_eq!(server.fact_count().await, 0);
}
