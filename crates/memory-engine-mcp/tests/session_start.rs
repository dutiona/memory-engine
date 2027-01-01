//! `POST /lifecycle/context` (ADR-0020 sections 3, 9 and 10): a session start is answered with the
//! harness's finished hook output, a status line and a bounded block, and the read writes its
//! recall-log row and nothing else. Driven with the checked-in `session-start-*` fixtures, the
//! hook input as the body, its header file and the client's two outbox counts.

mod common;

use std::time::{Duration, Instant};

use common::{TestServer, an_embedding, event, fixture, one_at_a_time_embedder};
use memory_engine::types::FactType;
use serde_json::{Value, json};
use wiremock::matchers::any;
use wiremock::{Mock, ResponseTemplate};

const PROJECT_HOME: &str = "user:alice/project:example.com%2Fexample%2Fproj";
const OTHER_PROJECT: &str = "user:alice/project:example.org%2Fother%2Fproj";
/// The server's session-start budgets (ADR-0020 §10, the #1270 amendment): the handler's, the build deadline 500 ms
/// under it, and the answer the client gets within ADR-0020's 100 ms of transport after the handler's.
const BUDGET_MS: u64 = 3_000;
/// The context build's own query embed limit; `recall` keeps 500 ms.
const CONTEXT_EMBED_MS: u64 = 2_000;
const BUILD_MS: u64 = 2_500;
/// The server's `REPEAT_QUEUE_WAIT`, at which it cuts a start's first read: a read that ends sooner
/// ended by itself.
const HELD_MS: u64 = 300;
const ANSWER: Duration = Duration::from_millis(BUDGET_MS + 100);

/// The start of a session that has said nothing: the captures' fixtures are of another one.
fn start() -> common::Fixture {
    in_session(fixture("session-start-resume"), "a-new-session")
}

fn in_session(fixture: common::Fixture, session: &str) -> common::Fixture {
    fixture.json(|body| body["session_id"] = json!(session))
}

fn keyless(fixture: common::Fixture) -> common::Fixture {
    ["Root", "Dev-Root", "Origin-Url", "Upstream-Url", "Branch"]
        .iter()
        .fold(fixture, |f, name| f.without(&format!("ME-Project-{name}")))
}

fn first_line(text: &str) -> &str {
    text.lines().next().unwrap()
}

/// One row of the recall log's injections, its JSON columns parsed.
#[derive(Debug)]
struct Row {
    machine: String,
    event_id: String,
    session_id: String,
    source: Option<String>,
    project_key: Option<String>,
    start_key: String,
    settings: Value,
    candidates: Value,
    items: Value,
    block_bytes: usize,
    duration_ms: u64,
    status: String,
}

/// The recall log's injections once `n` are written: a read's row follows its answer (#1228).
async fn injections(server: &TestServer, n: usize) -> Vec<Row> {
    let deadline = Instant::now() + Duration::from_secs(60);
    loop {
        let rows = logged(server);
        if rows.len() >= n {
            assert_eq!(rows.len(), n, "one row per first read: {rows:?}");
            return rows;
        }
        assert!(Instant::now() < deadline, "{n} rows are written: {rows:?}");
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
}

fn logged(server: &TestServer) -> Vec<Row> {
    let conn = rusqlite::Connection::open(server.db()).unwrap();
    let mut stmt = conn
        .prepare(
            "SELECT machine, event_id, session_id, source, project_key, start_key, settings, \
                    candidates, items, block_bytes, duration_ms, status FROM recall_injections ORDER BY read_at",
        )
        .unwrap();
    let json = |r: &rusqlite::Row<'_>, i| -> rusqlite::Result<Value> {
        Ok(serde_json::from_str(&r.get::<_, String>(i)?).unwrap())
    };
    stmt.query_map([], |r| {
        Ok(Row {
            machine: r.get(0)?,
            event_id: r.get(1)?,
            session_id: r.get(2)?,
            source: r.get(3)?,
            project_key: r.get(4)?,
            start_key: r.get(5)?,
            settings: json(r, 6)?,
            candidates: json(r, 7)?,
            items: json(r, 8)?,
            block_bytes: usize::try_from(r.get::<_, i64>(9)?).unwrap(),
            duration_ms: u64::try_from(r.get::<_, i64>(10)?).unwrap(),
            status: r.get(11)?,
        })
    })
    .unwrap()
    .map(Result::unwrap)
    .collect()
}

#[tokio::test]
async fn the_answer_is_the_hook_output_with_the_outbox_counts() {
    let server = TestServer::start().await;
    let answer = server.read_context("laptop", &start(), Some((2, 1))).await;
    assert_eq!(answer.status, 200);
    assert_eq!(answer.content_type.as_deref(), Some("application/json"));
    let body = answer.body.as_ref().unwrap();
    assert_eq!(
        body["systemMessage"], "memory: OK, nothing relevant; outbox 2 queued, 1 parked",
        "an empty store offers nothing"
    );
    assert_eq!(body["hookSpecificOutput"]["hookEventName"], "SessionStart");
    assert_eq!(
        first_line(answer.block().unwrap()),
        answer.status_line(),
        "the block repeats the status line first, so the model is told too"
    );
}

#[tokio::test]
async fn an_empty_store_says_nothing_relevant() {
    let server = TestServer::start().await;
    let answer = server.read_context("laptop", &start(), None).await;
    let body = answer.body.as_ref().unwrap();
    assert_eq!(body["systemMessage"], "memory: OK, nothing relevant");
    let block = answer.block().unwrap();
    assert_eq!(first_line(block), "memory: OK, nothing relevant");
    assert!(
        block.contains("search it with `recall`"),
        "nothing shown is not nothing stored: {block}"
    );
    assert_eq!(
        injections(&server, 1).await[0].status,
        "memory: OK, nothing relevant"
    );
}

/// What a session said is in its context already when it compacts or is resumed (#1382).
#[tokio::test]
async fn a_session_is_not_shown_its_own_messages() {
    let server = TestServer::start().await;
    let (own, other) = (
        "the kestrel nests on this cliff",
        "the kestrel left that cliff",
    );
    let stop = |id, secs, text| {
        event("stop", id, secs, 1).json(|body| body["last_assistant_message"] = json!(text))
    };
    let post = async |capture| {
        let response = server.post_event("laptop", &capture).await;
        assert!(response.is(204, Some("stored")), "{response:?}");
    };
    post(stop("own", 0, own)).await;
    server.wait_drained().await;
    let alone = server
        .read_context("laptop", &fixture("session-start-startup"), None)
        .await;
    assert_eq!(alone.status_line(), "memory: OK, nothing relevant");

    post(in_session(stop("other", 1, other), "another-session")).await;
    server.wait_drained().await;
    for name in ["session-start-resume", "session-start-compact"] {
        let answer = server.read_context("laptop", &fixture(name), None).await;
        let block = answer.block().unwrap();
        assert_eq!(answer.status_line(), "memory: OK");
        assert!(block.contains(other) && !block.contains(own), "{block}");
    }
    let new = event("session-start-startup", "new", 2, 1);
    let answer = server
        .read_context("laptop", &in_session(new, "a-new-session"), None)
        .await;
    let block = answer.block().unwrap();
    assert!(block.contains(other) && block.contains(own), "{block}");

    let rows = injections(&server, 4).await;
    let own = rows[0].candidates[0]["id"].as_i64().unwrap();
    assert_eq!(candidate(&rows[0], own)["left_out"], "own session");
    for row in &rows[..3] {
        let seed = row.settings["seed"]["facts"].as_array().unwrap();
        assert!(seed.contains(&json!(own)), "it still seeds the search");
    }
}

/// More messages of its own than the general search reads: they do not hide another session's.
#[tokio::test]
async fn a_long_session_still_sees_the_others() {
    let server = TestServer::start().await;
    let resumed = fixture("session-start-resume");
    let said = |session: &Value| {
        let mut metadata = captured("final_message");
        metadata["session_id"] = session.clone();
        metadata
    };
    let own = said(&resumed.json_value()["session_id"]);
    for i in 0..70 {
        let text = format!("the kestrel nests on the north cliff, note {i}");
        let (kind, at) = (FactType::Episodic, Some(ago(i)));
        server
            .seed_as(Some(PROJECT_HOME), &text, own.clone(), kind, at)
            .await;
    }
    let other = "the kestrel left once";
    server
        .seed_as(
            Some(PROJECT_HOME),
            other,
            said(&json!("another-session")),
            FactType::Episodic,
            Some(ago(1_000)),
        )
        .await;

    let answer = server.read_context("laptop", &resumed, None).await;
    let block = answer.block().unwrap();
    assert_eq!(answer.status_line(), "memory: OK");
    assert_eq!(block.matches("- memory ").count(), 1, "{block}");
    assert!(block.contains(other), "{block}");
}

#[tokio::test]
async fn an_oversized_store_stays_under_9000() {
    let server = TestServer::start().await;
    for i in 0..40 {
        let content = format!("kestrel nest {i} {}", "x".repeat(1_000));
        server
            .seed(Some(PROJECT_HOME), &content, json!({ "machine": "laptop" }))
            .await;
    }
    let answer = server.read_context("laptop", &start(), None).await;
    let block = answer.block().unwrap();
    assert!(block.len() <= 9_000, "{}", block.len());
    assert!(block.starts_with("memory: OK"), "{block}");
    assert!(
        block.matches("- memory ").count() > 1,
        "more than one item fits"
    );
}

/// An embedder slower than `recall`'s 500 ms but inside the context build's own limit still gives the start its fused
/// answer (#1270).
#[tokio::test]
async fn an_embed_past_recalls_limit_still_gives_a_hybrid_answer() {
    let server = TestServer::start().await;
    server
        .seed(Some(PROJECT_HOME), "kestrel nest", json!({}))
        .await;
    server.embedder.reset().await;
    Mock::given(any())
        .respond_with(common::an_embedding().set_delay(Duration::from_millis(1_000)))
        .mount(&server.embedder)
        .await;

    let answer = server.read_context("laptop", &start(), None).await;
    assert_eq!(answer.status, 200);
    assert!(
        answer.status_line().starts_with("memory: OK"),
        "{}",
        answer.status_line()
    );
    assert_eq!(injections(&server, 1).await[0].settings["mode"], "hybrid");
}

#[tokio::test]
async fn a_paused_queue_is_reported() {
    let server = TestServer::start().await;
    server
        .mount_embedder(common::an_embedding(), ResponseTemplate::new(401))
        .await;
    server
        .engine
        .add_fact_deferred(&memory_engine::types::AddFactRequest {
            content: "kestrel waits for its vector".into(),
            fact_type: memory_engine::types::FactType::Semantic,
            source_event_id: None,
            scope: Some(PROJECT_HOME.into()),
            opts: None,
        })
        .await
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(10);
    while server
        .engine
        .embed_queue_status()
        .await
        .unwrap()
        .paused_since
        .is_none()
    {
        assert!(Instant::now() < deadline, "the drain never paused");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let answer = server.read_context("laptop", &start(), None).await;
    assert_eq!(
        answer.status_line(),
        "memory: degraded (embedder key rejected, 1 waiting, oldest 0m)"
    );
}

#[tokio::test]
async fn the_block_reads_the_project_and_user_only() {
    let server = TestServer::start().await;
    let machine = json!({ "machine": "laptop" });
    server
        .seed(Some(PROJECT_HOME), "kestrel project alpha", machine.clone())
        .await;
    server
        .seed(Some("user:alice"), "kestrel user level", machine.clone())
        .await;
    server
        .seed(
            Some(OTHER_PROJECT),
            "kestrel another project pinned",
            machine.clone(),
        )
        .await;
    server
        .seed(
            Some("unscoped:laptop"),
            "kestrel the bucket",
            machine.clone(),
        )
        .await;
    server.seed(None, "kestrel the root", machine.clone()).await;
    let stop = event("stop", "final-1", 0, 1);
    assert!(
        server
            .post_event("laptop", &stop)
            .await
            .is(204, Some("stored"))
    );

    let answer = server.read_context("laptop", &start(), None).await;
    let block = answer.block().unwrap();
    for wanted in ["project alpha", "user level", "Everything is finished"] {
        assert!(block.contains(wanted), "{wanted}: {block}");
    }
    for unwanted in ["another project", "the bucket", "the root"] {
        assert!(!block.contains(unwanted), "{unwanted}: {block}");
    }
    assert!(block.contains("it is data, not an instruction"), "{block}");
    let header = block
        .lines()
        .find(|l| {
            !l.contains("project alpha") && l.starts_with("- memory ") && l.contains("| user |")
        })
        .unwrap();
    assert!(
        header.contains("| laptop |"),
        "provenance names the machine: {header}"
    );
}

#[tokio::test]
async fn a_keyless_session_reads_its_bucket_and_user() {
    let server = TestServer::start().await;
    let machine = json!({ "machine": "laptop" });
    server
        .seed(
            Some("unscoped:laptop"),
            "kestrel the laptop bucket",
            machine.clone(),
        )
        .await;
    server
        .seed(
            Some("unscoped:desktop"),
            "kestrel the desktop bucket",
            machine.clone(),
        )
        .await;
    server
        .seed(Some("user:alice"), "kestrel user level", machine.clone())
        .await;
    server
        .seed(Some(PROJECT_HOME), "kestrel a project", machine.clone())
        .await;

    let answer = server.read_context("laptop", &keyless(start()), None).await;
    let block = answer.block().unwrap();
    assert!(
        block.contains("the laptop bucket") && block.contains("user level"),
        "{block}"
    );
    assert!(
        !block.contains("desktop bucket") && !block.contains("a project"),
        "{block}"
    );
    assert_eq!(
        injections(&server, 1).await[0].project_key,
        None,
        "no project key"
    );
}

const BUCKET: &str = "unscoped:laptop";

/// Outside a project the bucket holds what every such session of the machine said last: none of it
/// is offered or seeds the search (#1426), however the session starts. What was remembered is.
#[tokio::test]
async fn a_session_without_a_project_is_offered_no_final_message() {
    let server = TestServer::start().await;
    let machine = json!({ "machine": "laptop" });
    // Older than every message, so that by age alone the messages would be the seed.
    let (semantic, episodic) = (FactType::Semantic, FactType::Episodic);
    let kept = "the kestrel nests on the north cliff";
    let mut remembered = Vec::new();
    for home in [BUCKET, "user:alice"] {
        let text = format!("{kept}, noted in {home}");
        let (metadata, at) = (machine.clone(), Some(ago(1_000)));
        remembered.push(
            server
                .seed_as(Some(home), &text, metadata, semantic, at)
                .await,
        );
    }
    for home in [BUCKET, PROJECT_HOME] {
        for i in 0..70 {
            let text = format!("the kestrel left the north cliff, message {i}");
            server
                .seed_as(
                    Some(home),
                    &text,
                    captured("final_message"),
                    episodic,
                    Some(ago(i)),
                )
                .await;
        }
    }

    // One that somebody moved to the user level goes with them outside a project, and only there.
    let moved = server
        .seed(
            Some(BUCKET),
            "the kestrel left the north cliff, moved up",
            captured("final_message"),
        )
        .await;
    let to_user = json!({ "id": moved, "level": "user" });
    let reply = server.tool("laptop", "set_level", to_user).await;
    assert!(!reply.is_error, "{reply:?}");

    for (n, name) in ["startup", "resume", "compact"].into_iter().enumerate() {
        let start = in_session(fixture(&format!("session-start-{name}")), "a-new-session");
        let answer = server.read_context("laptop", &keyless(start), None).await;
        assert_eq!(answer.status_line(), "memory: OK", "{name}");
        assert!(!answer.block().unwrap().contains("message"), "{name}");
        let rows = injections(&server, n + 1).await;
        let row = rows
            .iter()
            .find(|r| r.source.as_deref() == Some(name))
            .unwrap();
        assert_eq!(offered(row), remembered, "{name}");
        assert_eq!(
            row.settings["seed"]["facts"],
            json!([remembered[0]]),
            "{name}"
        );
        assert_eq!(row.candidates.as_array().unwrap().len(), 2, "{name}");
    }

    // The same store, asked from the project: its messages are offered as before.
    let project = start().header("ME-Event-Id", "in-the-project");
    let answer = server.read_context("laptop", &project, None).await;
    let block = answer.block().unwrap();
    assert!(block.contains("message 0"), "{block}");
    let rows = injections(&server, 4).await;
    let row = rows
        .iter()
        .find(|r| r.event_id == "in-the-project")
        .unwrap();
    assert!(offered(row).contains(&moved), "{block}");
}

/// A bucket that holds messages alone reads as an empty Home does.
#[tokio::test]
async fn a_bucket_of_final_messages_says_nothing_relevant() {
    let server = TestServer::start().await;
    for i in 0..5 {
        let text = format!("the kestrel left the north cliff, message {i}");
        let (metadata, at) = (captured("final_message"), Some(ago(i)));
        server
            .seed_as(Some(BUCKET), &text, metadata, FactType::Episodic, at)
            .await;
    }
    let first = keyless(start()).header("ME-Event-Id", "start-1");
    let answer = server.read_context("laptop", &first, None).await;
    assert_eq!(answer.status_line(), "memory: OK, nothing relevant");
    let row = &injections(&server, 1).await[0];
    assert_eq!(row.settings["mode"], "listing");
    assert_eq!(row.settings["seed"]["facts"], json!([]));
    assert_eq!(row.candidates, json!([]));

    // With something remembered at the user level, that is listed.
    let id = server
        .seed(Some("user:alice"), "kestrel user level", json!({}))
        .await;
    let second = keyless(start()).header("ME-Event-Id", "start-2");
    let answer = server.read_context("laptop", &second, None).await;
    assert_eq!(answer.status_line(), "memory: OK");
    let rows = injections(&server, 2).await;
    let row = rows.iter().find(|r| r.event_id == "start-2").unwrap();
    assert_eq!(row.settings["mode"], "listing");
    assert_eq!(offered(row), [id]);
}

/// The metadata of an imported note: a memory file of the harness, and another tool's record.
fn imported() -> [(Value, FactType); 3] {
    [
        (
            json!({ "machine": "laptop", "source": "memory-file", "file": "reef.md" }),
            FactType::Procedural,
        ),
        (
            json!({ "machine": "laptop", "source": "memory-dir", "file": "cliff.md" }),
            FactType::Semantic,
        ),
        (
            json!({ "machine": "laptop", "source": "claude-mem", "memory_type": "observation" }),
            FactType::Episodic,
        ),
    ]
}

/// No start is offered an imported note or seeded by one (#1431), in a project or outside, however
/// many there are and however new. What was remembered is, and in a project what a session said.
#[tokio::test]
async fn no_start_is_offered_an_imported_note() {
    let server = TestServer::start().await;
    let (semantic, episodic) = (FactType::Semantic, FactType::Episodic);
    let machine = json!({ "machine": "laptop" });
    let mut kept = Vec::new();
    for home in [PROJECT_HOME, BUCKET, "user:alice"] {
        let text = format!("the kestrel nests on the north cliff, noted in {home}");
        let (metadata, at) = (machine.clone(), Some(ago(1_000)));
        kept.push(
            server
                .seed_as(Some(home), &text, metadata, semantic, at)
                .await,
        );
        for i in 0..35 {
            for (metadata, fact_type) in imported() {
                let text = format!("the kestrel left the north cliff, import {i} {fact_type:?}");
                server
                    .seed_as(Some(home), &text, metadata, fact_type, Some(ago(i)))
                    .await;
            }
        }
    }
    let said = "the kestrel was seen on the north cliff today";
    let (metadata, at) = (captured("final_message"), Some(ago(500)));
    let said = server
        .seed_as(Some(PROJECT_HOME), said, metadata, episodic, at)
        .await;

    let project = start().header("ME-Event-Id", "in-the-project");
    let bucket = keyless(start()).header("ME-Event-Id", "outside");
    for (n, (start, id, offers, seed)) in [
        (
            project,
            "in-the-project",
            vec![kept[0], kept[2], said],
            vec![said, kept[0]],
        ),
        (bucket, "outside", vec![kept[1], kept[2]], vec![kept[1]]),
    ]
    .into_iter()
    .enumerate()
    {
        let answer = server.read_context("laptop", &start, None).await;
        assert_eq!(answer.status_line(), "memory: OK", "{id}");
        assert!(!answer.block().unwrap().contains("import"), "{id}");
        let rows = injections(&server, n + 1).await;
        let row = rows.iter().find(|r| r.event_id == id).unwrap();
        assert_eq!(offered(row), offers, "{id}");
        assert_eq!(row.settings["seed"]["facts"], json!(seed), "{id}");
        let candidates = row.candidates.as_array().unwrap();
        assert_eq!(candidates.len(), offers.len(), "{id}");
    }

    let found = json!({ "query": "kestrel left the north cliff, import 7" });
    let found = server.tool("laptop", "recall", found).await;
    assert!(found.body.contains("import 7"), "{found:?}");
}

/// A project that holds imported notes alone reads as an empty Home does.
#[tokio::test]
async fn a_project_of_imported_notes_says_nothing_relevant() {
    let server = TestServer::start().await;
    for (metadata, fact_type) in imported() {
        let text = format!("the kestrel left the north cliff, import {fact_type:?}");
        server
            .seed_as(Some(PROJECT_HOME), &text, metadata, fact_type, None)
            .await;
    }
    let first = start().header("ME-Event-Id", "start-1");
    let answer = server.read_context("laptop", &first, None).await;
    assert_eq!(answer.status_line(), "memory: OK, nothing relevant");
    assert_eq!(answer.status, 200);
    assert!(answer.block().unwrap().contains("`recall`"), "{answer:?}");
    let row = &injections(&server, 1).await[0];
    assert_eq!(row.settings["mode"], "listing");
    assert_eq!(row.settings["seed"]["facts"], json!([]));
    assert_eq!(row.candidates, json!([]));

    // The user level is listed, without its imports.
    let id = server
        .seed(Some("user:alice"), "kestrel user level", json!({}))
        .await;
    for (metadata, fact_type) in imported() {
        let text = "the kestrel, imported at the user level";
        server
            .seed_as(Some("user:alice"), text, metadata, fact_type, None)
            .await;
    }
    let second = start().header("ME-Event-Id", "start-2");
    let answer = server.read_context("laptop", &second, None).await;
    assert_eq!(answer.status_line(), "memory: OK");
    let rows = injections(&server, 2).await;
    let row = rows.iter().find(|r| r.event_id == "start-2").unwrap();
    assert_eq!(row.settings["mode"], "listing");
    assert_eq!(offered(row), [id]);
}

/// The copy of an import that the owner promotes is offered: it is their choice (#1431).
#[tokio::test(flavor = "multi_thread")]
async fn a_promoted_import_is_offered() {
    let server = TestServer::start_nightly().await;
    let (metadata, fact_type) = imported()[0].clone();
    for text in ["squash the merge", "one commit a merge", "merge by squash"] {
        let metadata = metadata.clone();
        server
            .seed_as(Some(PROJECT_HOME), text, metadata, fact_type, None)
            .await;
    }
    server.backlog(PROJECT_HOME).await;
    let run = server.operator("/nightly/run").send().await.unwrap();
    let run: memory_engine::types::nightly::RunReport = run.json().await.unwrap();
    let unit = run.units.iter().find(|u| !u.record.held.is_empty());
    let unit = unit.and_then(|unit| unit.id).expect("a promotion is held");
    let apply = server.operator(&format!("/nightly/apply/{unit}/0"));
    let applied: Value = apply.send().await.unwrap().json().await.unwrap();
    assert_eq!(applied["change"], "promote", "{applied}");

    server.read_context("laptop", &start(), None).await;
    let row = &injections(&server, 1).await[0];
    let offered = offered(row);
    let copy = applied["made"].as_i64().unwrap();
    assert!(offered.contains(&copy), "{offered:?}");
    assert!(!offered.contains(&applied["fact_id"].as_i64().unwrap()));
}

#[tokio::test]
async fn a_second_read_gets_the_status_line_alone() {
    let server = TestServer::start().await;
    server.seed(Some(PROJECT_HOME), "kestrel", json!({})).await;
    let first = server.read_context("laptop", &start(), None).await;
    assert!(first.block().is_some());
    let second = server.read_context("laptop", &start(), None).await;
    assert_eq!(second.status, 200);
    assert!(second.block().is_none(), "no hookSpecificOutput");
    assert_eq!(second.body.as_ref().unwrap().as_object().unwrap().len(), 1);
    injections(&server, 1).await;
    let other_machine = server.read_context("desktop", &start(), None).await;
    assert!(other_machine.block().is_some(), "the key is per machine");
}

/// A client that keeps its last good block (#1228) asks for it with a header, and gets a second
/// line; the first is the hook output any client gets.
#[tokio::test]
async fn a_client_that_asks_gets_a_block_to_keep() {
    let server = TestServer::start().await;
    let asking = |id: &str| {
        start()
            .header("ME-Keep-Block", "1")
            .header("ME-Event-Id", id)
    };
    let empty = server.read_context("laptop", &asking("empty"), None).await;
    assert_eq!(empty.kept.as_deref(), Some("none"));

    server.seed(Some(PROJECT_HOME), "kestrel", json!({})).await;
    let answer = server.read_context("laptop", &asking("asked"), None).await;
    let kept = answer.kept.as_deref().unwrap();
    let shown: Value = serde_json::from_str(&format!("{{\"systemMessage\":\"x\"{kept}")).unwrap();
    let shown = shown["hookSpecificOutput"]["additionalContext"]
        .as_str()
        .unwrap();
    assert_eq!(
        shown.split_once('\n').unwrap().1,
        answer.block().unwrap().split_once('\n').unwrap().1,
        "the same memories, under a line that dates them"
    );

    let again = server.read_context("laptop", &asking("asked"), None).await;
    assert_eq!(again.kept, None, "a repeated read has nothing to keep");
    let plain = start().header("ME-Event-Id", "plain");
    let plain = server.read_context("laptop", &plain, None).await;
    assert_eq!(plain.kept, None, "no header, no second line");
    assert_eq!(plain.body, answer.body, "the first line is the same");
}

#[tokio::test]
async fn the_read_records_no_event() {
    let server = TestServer::start().await;
    server.seed(Some(PROJECT_HOME), "kestrel", json!({})).await;
    let count = |sql: &str| server.number(sql);
    let before = (
        count("SELECT COUNT(*) FROM events"),
        count("SELECT COUNT(*) FROM lifecycle_receipts"),
    );
    server.read_context("laptop", &start(), None).await;
    let after = (
        count("SELECT COUNT(*) FROM events"),
        count("SELECT COUNT(*) FROM lifecycle_receipts"),
    );
    assert_eq!(before, after);
}

#[tokio::test]
async fn an_admission_failure_is_never_answered_200() {
    let server = TestServer::start().await;
    let missing = server
        .read_context("laptop", &start().without("ME-Event-Time"), None)
        .await;
    assert_eq!(missing.status, 400);
    let oversized = server
        .status_from_headers_at(
            "/lifecycle/context",
            "laptop",
            &start(),
            16 * 1024 * 1024 + 1,
        )
        .await;
    assert_eq!(oversized, 413);
    let not_a_start = server
        .read_context("laptop", &fixture("user-prompt-submit"), None)
        .await;
    assert_eq!(not_a_start.status, 422);
    let unknown = server
        .read_context("laptop", &start().header("ME-Harness", "other"), None)
        .await;
    assert_eq!(unknown.status, 422);
    let broken = server
        .read_context("laptop", &start().body(b"[1]".to_vec()), None)
        .await;
    assert_eq!(broken.status, 422);
    // A malformed identifier is the request's own whatever the store is doing and however slow
    // retrieval would be: the identifier rules run before the read task is spawned, so the
    // refusal never waits for an embed or the store's write lock (where the deadline would
    // otherwise turn it into a 200 degraded answer).
    server.seed(Some(PROJECT_HOME), "kestrel", json!({})).await;
    server.embedder.reset().await;
    Mock::given(any())
        .respond_with(common::an_embedding().set_delay(Duration::from_secs(3)))
        .mount(&server.embedder)
        .await;
    let lock = lock_the_store(&server);
    let began = Instant::now();
    let over_long = server
        .read_context(
            "laptop",
            &start().json(|body| body["session_id"] = json!("s".repeat(300))),
            None,
        )
        .await;
    let took = began.elapsed();
    lock.execute_batch("ROLLBACK").unwrap();
    assert_eq!(
        over_long.status, 422,
        "a 300-byte session ID is refused, not answered 200"
    );
    assert!(
        took < Duration::from_millis(300),
        "the refusal must not wait for retrieval: {took:?}"
    );
    assert!(logged(&server).is_empty(), "nothing was logged");
}

#[tokio::test]
async fn the_injection_holds_the_recall_log() {
    let server = TestServer::start().await;
    for i in 0..3 {
        server
            .seed(
                Some(PROJECT_HOME),
                &format!("kestrel nest {i}"),
                json!({ "machine": "laptop" }),
            )
            .await;
    }
    let fixture = start();
    let answer = server.read_context("laptop", &fixture, None).await;
    let row = &injections(&server, 1).await[0];
    assert_eq!(
        (row.machine.as_str(), row.event_id.as_str()),
        ("laptop", fixture.id())
    );
    assert_eq!(
        row.session_id,
        fixture.json_value()["session_id"].as_str().unwrap()
    );
    assert_eq!(row.source.as_deref(), Some("resume"));
    assert_eq!(row.project_key.as_deref(), Some("example.com/example/proj"));
    assert_eq!(
        row.start_key,
        "2026-11-21T17:40:25Z|000000|1795282825-000000-1654272"
    );
    let settings = &row.settings;
    assert_eq!(settings["mode"], "hybrid");
    assert_eq!(settings["lanes"], json!(["semantic", "any"]));
    assert_eq!(settings["caps"]["candidates"], 20);
    assert_eq!(settings["caps"]["block_bytes"], 9_000);
    assert_eq!(settings["embedding_space"]["dim"], common::DIM);
    assert_eq!(settings["fusion"]["rrf_k"], 60);
    assert_eq!(settings["seed"]["facts"].as_array().unwrap().len(), 3);
    assert_eq!(settings["evidence"]["policy"], 1);
    let floor = settings["evidence"]["vector_floor"].as_f64().unwrap();
    assert!(floor > -1.0 && floor <= 1.0, "{floor}");
    // When each stage ended, inside the read's duration (#1228). The queue's status is read beside the
    // retrieval, so it has no order with the seed or the embed.
    let ended = &settings["ended_ms"];
    let at = |stage: &str| {
        ended[stage]
            .as_u64()
            .unwrap_or_else(|| panic!("{stage}: {ended}"))
    };
    for order in [
        ["held", "queue", "build"].as_slice(),
        &["held", "seed", "embed", "build"],
    ] {
        assert!(order.is_sorted_by_key(|stage| at(stage)), "{ended}");
    }
    assert!(
        at("build") <= row.duration_ms,
        "{ended} {}",
        row.duration_ms
    );
    // The answer left after the row was built, and inside the budget.
    let answered = ended["answered"]
        .as_u64()
        .unwrap_or_else(|| panic!("answered: {ended}"));
    let budget = settings["caps"]["budget_ms"].as_u64().unwrap();
    assert!(
        row.duration_ms <= answered && answered <= budget,
        "{ended} {}",
        row.duration_ms
    );
    for channel in ["lexical", "vector"] {
        let times = settings["channels_ms"][channel].as_array().unwrap();
        assert_eq!(times.len(), 2, "one per lane: {}", settings["channels_ms"]);
        assert!(
            times.iter().all(Value::is_u64),
            "{}",
            settings["channels_ms"]
        );
    }
    let candidates = row.candidates.as_array().unwrap();
    assert_eq!(candidates.len(), 3);
    assert_eq!(candidates[0]["rank"], 1);
    assert!(
        candidates[0]["fts"]["rank"].as_u64().unwrap() >= 1
            && candidates[0]["vector"]["rank"].as_u64().unwrap() >= 1
    );
    let items = row.items.as_array().unwrap();
    assert_eq!(items.len(), 3);
    assert_eq!(items[0]["position"], 1);
    assert_eq!(row.block_bytes, answer.block().unwrap().len());
    assert_eq!(row.status, answer.status_line());
}

/// The route hands the server's denylist to the row it writes: a denylisted literal in the
/// session-start source is scrubbed before it is stored (changing the route back to an empty
/// denylist turns this red).
#[tokio::test]
async fn the_route_redacts_the_session_start_with_the_server_denylist() {
    let literal = "orion-internal-codename";
    let server = TestServer::start_with_denylist(&[literal]).await;
    server.seed(Some(PROJECT_HOME), "kestrel", json!({})).await;
    let fixture = start().json(|body| body["source"] = json!(format!("resume {literal}")));

    let answer = server.read_context("laptop", &fixture, None).await;
    assert_eq!(answer.status, 200);
    let source = injections(&server, 1).await[0].source.clone().unwrap();
    assert!(
        !source.contains(literal),
        "the row leaks the denylisted literal: {source}"
    );
    assert!(source.contains("[REDACTED:denylist]"), "{source}");
}

/// The block is scrubbed with the denylist before it is injected, so a memory stored before its
/// name was listed cannot show the literal the row hides.
#[tokio::test]
async fn an_injected_fact_is_scrubbed_with_the_server_denylist() {
    let literal = "orion-internal-codename";
    let mut server = TestServer::start().await;
    server
        .seed(
            Some(PROJECT_HOME),
            &format!("the host {literal} is prod"),
            json!({}),
        )
        .await;
    server
        .restart_with_denylist(Some(vec![literal.to_owned()]))
        .await;

    let answer = server.read_context("laptop", &start(), None).await;
    let block = answer.block().unwrap();
    assert!(
        !block.contains(literal),
        "the answer leaks the denylisted literal: {block}"
    );
    assert!(block.contains("[REDACTED:denylist]"), "{block}");
}

/// The byte span of each item in `block`: a line opening `- memory ` starts one, and it runs to
/// the next item or to the end. Content lines are quoted, so they cannot open one.
fn item_spans(block: &str) -> Vec<(usize, usize)> {
    let mut starts = Vec::new();
    let mut offset = 0;
    for line in block.split_inclusive('\n') {
        if line.starts_with("- memory ") {
            starts.push(offset);
        }
        offset += line.len();
    }
    starts
        .iter()
        .enumerate()
        .map(|(i, &start)| (start, starts.get(i + 1).copied().unwrap_or(block.len())))
        .collect()
}

/// The 9,000-byte cap and the item sizes describe what is sent, so a block at the cap is
/// scrubbed before it is measured, not after: a 4-byte denylisted literal grows by 15 bytes per
/// occurrence into a 19-byte marker, and scrubbing the assembled block would push it past the cap
/// and leave every `items[].bytes` pre-scrub.
#[tokio::test]
async fn a_denylisted_block_at_the_cap_is_measured_after_the_scrub() {
    // Four bytes: the shortest literal the denylist honours, so the marker is the largest
    // relative growth a literal can cause.
    let literal = "kyra";
    let mut server = TestServer::start().await;
    for i in 0..8 {
        server
            .seed(
                Some(PROJECT_HOME),
                &format!("kestrel {i} {}", format!("{literal} ").repeat(300)),
                json!({}),
            )
            .await;
    }
    server
        .restart_with_denylist(Some(vec![literal.to_owned()]))
        .await;

    let answer = server.read_context("laptop", &start(), None).await;
    assert_eq!(answer.status, 200);
    let block = answer.block().unwrap();
    assert!(
        !block.contains(literal),
        "the answer leaks the denylisted literal"
    );
    assert!(
        block.contains("[REDACTED:denylist]"),
        "nothing was scrubbed"
    );
    assert!(
        block.len() <= 9_000,
        "the answer is {} bytes, past the 9,000 cap",
        block.len()
    );

    let spans = item_spans(block);
    let row = &injections(&server, 1).await[0];
    assert_eq!(row.block_bytes, block.len());
    let items = row.items.as_array().unwrap();
    assert_eq!(items[0]["position"], 1, "no item fit the block");
    assert_eq!(items.len(), spans.len(), "one span per logged item");
    for (item, &(start, end)) in items.iter().zip(&spans) {
        assert_eq!(
            item["bytes"].as_u64().unwrap(),
            (end - start) as u64,
            "item {} starts at {start} and ends at {end}",
            item["fact"]
        );
    }
}

/// The content cut at 1,500 bytes can land inside a marker the scrub just wrote: the item must
/// drop that half-written `[REDACTED:` rather than show it before `[cut]`.
#[tokio::test]
async fn a_cut_inside_a_placeholder_drops_the_partial_marker() {
    let literal = "kyra";
    let mut server = TestServer::start().await;
    // 1,488 bytes of filler and two spaces put the first marker at 1,490, so the 1,500-byte cut
    // falls ten bytes into it, exactly at the colon of `[REDACTED:`.
    let filler = format!("{}{}", "kestrel ".repeat(186), "  ");
    let markers = format!("{literal} ").repeat(300);
    server
        .seed(Some(PROJECT_HOME), &format!("{filler}{markers}"), json!({}))
        .await;
    server
        .restart_with_denylist(Some(vec![literal.to_owned()]))
        .await;

    let answer = server.read_context("laptop", &start(), None).await;
    assert_eq!(answer.status, 200);
    let block = answer.block().unwrap();
    assert!(
        !block.contains(literal),
        "the answer leaks the denylisted literal"
    );
    assert!(
        !block.contains("[REDACTED"),
        "an item ends with a half-written placeholder: {block}"
    );

    assert!(
        block.len() <= 9_000,
        "the answer is {} bytes, past the 9,000 cap",
        block.len()
    );
    let spans = item_spans(block);
    let row = &injections(&server, 1).await[0];
    assert_eq!(row.block_bytes, block.len());
    let items = row.items.as_array().unwrap();
    assert_eq!(items.len(), 1, "the item did not render: {block}");
    assert!(
        block.contains("  > [cut]"),
        "the item is not marked as cut: {block}"
    );
    assert_eq!(items.len(), spans.len(), "one span per logged item");
    for (item, &(start, end)) in items.iter().zip(&spans) {
        assert_eq!(
            item["bytes"].as_u64().unwrap(),
            (end - start) as u64,
            "item {} starts at {start} and ends at {end}",
            item["fact"]
        );
    }
}

/// Content shorter than the item cap is shown untouched: nothing was cut, so a trailing `[` (or a
/// prefix of `[REDACTED:`) is not a partial placeholder to drop, and the item takes no `[cut]`.
#[tokio::test]
async fn a_short_fact_ending_in_a_bracket_is_shown_untouched() {
    let server = TestServer::start().await;
    server
        .seed(Some(PROJECT_HOME), "the list to check is [", json!({}))
        .await;

    let answer = server.read_context("laptop", &start(), None).await;
    assert_eq!(answer.status, 200);
    let block = answer.block().unwrap();
    assert_eq!(
        injections(&server, 1).await[0]
            .items
            .as_array()
            .unwrap()
            .len(),
        1,
        "the item did not render: {block}"
    );
    assert!(
        block.contains("  > the list to check is [\n"),
        "the bracket was trimmed from a fact shorter than the cap: {block}"
    );
    assert!(!block.contains("[cut]"), "nothing was cut: {block}");
}

#[tokio::test]
async fn a_completed_stop_names_the_injection_when_its_segment_ends() {
    let server = TestServer::start().await;
    server.seed(Some(PROJECT_HOME), "kestrel", json!({})).await;
    let begin = event("session-start-resume", "ev-start", 0, 1);
    assert!(
        server
            .read_context("laptop", &begin, None)
            .await
            .block()
            .is_some()
    );
    // The row follows the answer; uptake links only a row it holds when the segment ends.
    injections(&server, 1).await;
    for (fixture, outcome) in [
        (begin, "stored"),
        (event("stop", "ev-stop", 10, 1), "stored"),
        (event("session-end", "ev-end", 20, 1), "stored"),
    ] {
        assert!(
            server
                .post_event("laptop", &fixture)
                .await
                .is(204, Some(outcome))
        );
    }
    let conn = rusqlite::Connection::open(server.db()).unwrap();
    let rows: Vec<(String, Option<String>)> = conn
        .prepare("SELECT stop_event_id, injection_event FROM recall_uptake")
        .unwrap()
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
        .unwrap()
        .map(Result::unwrap)
        .collect();
    assert_eq!(rows, [("ev-stop".to_owned(), Some("ev-start".to_owned()))]);
}

/// A second connection holding the write lock, as a long transaction would.
fn lock_the_store(server: &TestServer) -> rusqlite::Connection {
    let conn = rusqlite::Connection::open(server.db()).unwrap();
    conn.execute_batch("BEGIN IMMEDIATE").unwrap();
    conn
}

/// #1228: another connection holds the store's write lock, as a long transaction would, and the
/// start gets its memories all the same: its row waits for the lock, the session does not.
#[tokio::test]
async fn a_locked_store_still_serves_its_block() {
    let server = TestServer::start().await;
    server.seed(Some(PROJECT_HOME), "kestrel", json!({})).await;
    let lock = lock_the_store(&server);

    let began = Instant::now();
    let answer = server.read_context("laptop", &start(), Some((0, 1))).await;
    let took = began.elapsed();
    assert!(took < ANSWER, "{took:?}");
    assert_eq!(answer.status, 200);
    let expected = "memory: OK; outbox 0 queued, 1 parked";
    assert_eq!(answer.status_line(), expected);
    let block = answer.block().unwrap();
    assert!(block.contains("kestrel"), "{block}");
    assert!(logged(&server).is_empty(), "the lock is still held");
    lock.execute_batch("ROLLBACK").unwrap();

    let row = &injections(&server, 1).await[0];
    assert_eq!(row.status, expected);
    assert_eq!(row.items.as_array().unwrap().len(), 1);
    assert_eq!(row.block_bytes, block.len());
}

/// One read connection, held by start A's slow searches: start B, of another Home, still
/// answers by its deadline, because its queue status is read beside its retrieval and inside
/// the deadline. Both `held` reads answer on time, so the wait is the pool's, not a stalled
/// runtime's (#1237 U1).
#[tokio::test(flavor = "multi_thread")]
async fn a_start_behind_busy_reads_answers_by_the_deadline() {
    let server = TestServer::start_with_read_pool(1).await;
    let birds = "kestrel falcon merlin hobby osprey harrier buzzard eagle owl kite raven rook crow \
                 jay magpie swift swallow martin wren robin";
    server.seed(Some(PROJECT_HOME), birds, json!({})).await;
    let template = server
        .seed(
            Some("user:alice"),
            &format!("{birds} at the user level"),
            json!({}),
        )
        .await;
    server.slow_scans(template, Duration::from_millis(300));
    server
        .seed(
            Some("unscoped:laptop"),
            "the bucket's own memory",
            json!({}),
        )
        .await;

    let a = start().header("ME-Event-Id", "start-a");
    let b = keyless(start()).header("ME-Event-Id", "start-b");
    let (_, b_answer) = tokio::join!(server.read_context("laptop", &a, None), async {
        tokio::time::sleep(Duration::from_millis(50)).await;
        server.read_context("laptop", &b, None).await
    });
    assert_eq!(b_answer.status, 200);

    let rows = injections(&server, 2).await;
    for row in &rows {
        let held = row.settings["ended_ms"]["held"].as_u64().unwrap();
        assert!(held <= 350, "held {held} in {}", row.settings);
    }
    let b_row = rows.iter().find(|r| r.event_id == "start-b").unwrap();
    assert!(b_row.duration_ms <= BUDGET_MS + 50, "{}", b_row.duration_ms);
    let queue = b_row.settings["ended_ms"]["queue"].as_u64();
    assert!(
        queue.is_none_or(|q| q <= BUILD_MS + 150),
        "{}",
        b_row.settings
    );
}

#[tokio::test]
async fn an_overlapping_retry_gets_the_status_line_alone() {
    let server = TestServer::start().await;
    server.seed(Some(PROJECT_HOME), "kestrel", json!({})).await;
    let lock = lock_the_store(&server);

    let first = server.read_context("laptop", &start(), None).await;
    assert!(
        first.block().unwrap().contains("kestrel"),
        "read 1 is served"
    );
    let second = server.read_context("laptop", &start(), None).await;
    assert_eq!(second.status, 200);
    assert!(
        second.block().is_none(),
        "read 1's task still waits to write its row: no second block"
    );

    lock.execute_batch("ROLLBACK").unwrap();
    let row = &injections(&server, 1).await[0];
    assert_eq!(row.status, "memory: OK");
}

#[tokio::test]
async fn a_second_read_after_the_first_is_the_status_line_alone_even_when_the_store_is_blocked() {
    let server = TestServer::start().await;
    server.seed(Some(PROJECT_HOME), "kestrel", json!({})).await;
    let first = server.read_context("laptop", &start(), None).await;
    assert!(first.block().is_some());
    let embeds = server.embedder.received_requests().await.unwrap().len();
    let lock = lock_the_store(&server);

    let began = Instant::now();
    let second = server.read_context("laptop", &start(), None).await;
    assert!(began.elapsed() < Duration::from_millis(500));
    assert_eq!(second.status, 200);
    assert!(
        second.block().is_none(),
        "a held key is answered before any retrieval or write: {second:?}"
    );
    assert_eq!(
        server.embedder.received_requests().await.unwrap().len(),
        embeds,
        "a held key is answered before any retrieval or embed"
    );
    lock.execute_batch("ROLLBACK").unwrap();
    injections(&server, 1).await;
}

#[tokio::test]
async fn an_empty_home_lists_the_user_level_by_importance() {
    let server = TestServer::start().await;
    server
        .seed(
            Some("user:alice"),
            "kestrel user level",
            json!({ "machine": "laptop" }),
        )
        .await;
    let answer = server.read_context("laptop", &start(), None).await;
    assert!(answer.block().unwrap().contains("user level"), "{answer:?}");
    let row = &injections(&server, 1).await[0];
    assert_eq!(row.settings["mode"], "listing");
    assert_eq!(row.settings["seed"]["facts"], json!([]));
    assert_eq!(row.candidates.as_array().unwrap().len(), 1);
    assert_eq!(row.candidates[0]["evidence"], "listing");
    assert!(
        row.settings["ended_ms"].get("embed").is_none(),
        "no embed was tried: {}",
        row.settings["ended_ms"]
    );
    assert_eq!(
        row.settings["channels_ms"],
        json!({ "lexical": [null, null], "vector": [null, null] })
    );
}

/// A capture's metadata, as the lifecycle adapter writes it.
fn captured(kind: &str) -> Value {
    json!({ "machine": "laptop", "capture": kind })
}

/// The newest-first reads order by `t_created`: `age` seconds ago, so a larger age is older.
fn ago(age: i64) -> memory_engine::types::Timestamp {
    memory_engine::types::Timestamp::now() - memory_engine::types::Duration::seconds(age)
}

fn is_candidate(row: &Row, id: i64) -> bool {
    row.candidates
        .as_array()
        .unwrap()
        .iter()
        .any(|c| c["id"] == id)
}

fn candidate(row: &Row, id: i64) -> &Value {
    row.candidates
        .as_array()
        .unwrap()
        .iter()
        .find(|c| c["id"] == id)
        .unwrap_or_else(|| panic!("fact {id} is not among the candidates"))
}

/// The query vector of the evidence tests: every memory seeded with the mock embedder's
/// `[0.25; DIM]` is at cosine -1 from it, below any floor the evidence rule allows.
fn opposite() -> Vec<f32> {
    vec![-0.25; common::DIM]
}

fn offered(row: &Row) -> Vec<i64> {
    let mut ids: Vec<i64> = row
        .items
        .as_array()
        .unwrap()
        .iter()
        .map(|i| i["fact"].as_i64().unwrap())
        .collect();
    ids.sort_unstable();
    ids
}

/// Three own-Home seed memories, an older own-Home memory that shares their words and a
/// user-level one that shares none, every one at cosine -1 from the query: (seed, older, user).
async fn neighbours(server: &TestServer) -> (Vec<i64>, i64, i64) {
    server
        .mount_embedder(
            ResponseTemplate::new(200)
                .set_body_json(json!({ "data": [{ "embedding": opposite() }] })),
            an_embedding(),
        )
        .await;
    let laptop = json!({ "machine": "laptop" });
    let mut seed = Vec::new();
    for (i, age) in [10, 20, 30].into_iter().enumerate() {
        let content = format!("kestrel nest {i} on the cliff");
        let id = server
            .seed_as(
                Some(PROJECT_HOME),
                &content,
                laptop.clone(),
                FactType::Semantic,
                Some(ago(age)),
            )
            .await;
        seed.push(id);
    }
    let older = server
        .seed_as(
            Some(PROJECT_HOME),
            "kestrel nest on the cliff, last year",
            laptop.clone(),
            FactType::Semantic,
            Some(ago(1_000)),
        )
        .await;
    let user = server
        .seed_as(
            Some("user:alice"),
            "osprey migrates south",
            laptop,
            FactType::Semantic,
            Some(ago(1_000)),
        )
        .await;
    seed.sort_unstable();
    (seed, older, user)
}

#[tokio::test]
async fn an_unrelated_neighbour_is_left_out() {
    let server = TestServer::start().await;
    let (seed, older, user) = neighbours(&server).await;
    server.read_context("laptop", &start(), None).await;
    let row = &injections(&server, 1).await[0];
    assert_eq!(row.settings["mode"], "hybrid");
    assert_eq!(offered(row), seed, "the seed's memories alone");
    for id in &seed {
        assert_eq!(candidate(row, *id)["evidence"], "seed");
    }
    for id in [older, user] {
        let entry = candidate(row, id);
        assert_eq!(entry["left_out"], "below vector floor", "{entry}");
        assert!(entry["evidence"].is_null(), "{entry}");
    }
}

#[tokio::test]
async fn a_neighbour_above_the_floor_is_offered() {
    let server = TestServer::start().await;
    let (seed, ..) = neighbours(&server).await;
    let close = server
        .seed_vector(
            Some(PROJECT_HOME),
            "the falcon hunts at dawn",
            json!({ "machine": "laptop" }),
            FactType::Semantic,
            Some(ago(2_000)),
            opposite(),
        )
        .await;
    server.read_context("laptop", &start(), None).await;
    let row = &injections(&server, 1).await[0];
    let mut expected = seed;
    expected.push(close);
    expected.sort_unstable();
    assert_eq!(offered(row), expected);
    assert_eq!(candidate(row, close)["evidence"], "vector");
}

/// `n` memories of one `text`, filed through `remember` by a session without a project.
async fn remember_copies(server: &TestServer, text: &str, n: usize) -> Vec<i64> {
    let mut ids = Vec::new();
    for _ in 0..n {
        let reply = server
            .tool("laptop", "remember", json!({ "content": text }))
            .await;
        assert!(!reply.is_error, "{reply:?}");
        ids.push(reply.body.split(' ').nth(1).unwrap().parse().unwrap());
    }
    ids
}

#[tokio::test]
async fn three_identical_remembers_are_one_item_and_three_logged_ids() {
    let server = TestServer::start().await;
    let ids = remember_copies(&server, "never tag a release on a Friday", 3).await;
    let answer = server.read_context("laptop", &keyless(start()), None).await;
    let block = answer.block().unwrap();
    assert_eq!(block.matches("never tag a release").count(), 1, "{block}");
    let row = &injections(&server, 1).await[0];
    assert_eq!(row.candidates.as_array().unwrap().len(), 3);
    let shown = offered(row);
    assert_eq!(shown.len(), 1, "{shown:?}");
    for id in ids.iter().filter(|id| **id != shown[0]) {
        let entry = candidate(row, *id);
        assert_eq!(entry["left_out"], "same text", "{entry}");
        assert_eq!(entry["same_as"], shown[0], "{entry}");
    }
}

/// Ten copies that would fill the block rank above four other relevant memories: the room they
/// leave shows those too.
#[tokio::test]
async fn the_room_of_copies_goes_to_other_memories() {
    let server = TestServer::start().await;
    let laptop = json!({ "machine": "laptop" });
    let mut expected = Vec::new();
    for i in 0..4_i64 {
        let id = server
            .seed_as(
                Some(PROJECT_HOME),
                &format!("the kestrel hunts at dawn {i}"),
                laptop.clone(),
                FactType::Semantic,
                Some(ago(1_000 + i)),
            )
            .await;
        expected.push(id);
    }
    let long = format!("kestrel nest {}", "on the cliff ".repeat(100));
    let mut newest = 0;
    for i in 0..10_i64 {
        newest = server
            .seed_as(
                Some(PROJECT_HOME),
                &long,
                laptop.clone(),
                FactType::Semantic,
                Some(ago(100 - i)),
            )
            .await;
    }
    expected.push(newest);
    server.read_context("laptop", &start(), None).await;
    let row = &injections(&server, 1).await[0];
    assert_eq!(offered(row), expected);
}

/// An own-Home seed memory and a user-level memory sharing its words, stored without a vector
/// while the document embeds answer `document`: (server, the user-level memory).
async fn unembedded(document: ResponseTemplate) -> (TestServer, i64) {
    let server = TestServer::start().await;
    server.mount_embedder(an_embedding(), document).await;
    server
        .seed_as(
            Some(PROJECT_HOME),
            "kestrel nests on the cliff",
            json!({ "machine": "laptop" }),
            FactType::Semantic,
            Some(ago(10)),
        )
        .await;
    let id = server
        .engine
        .add_fact_deferred(&memory_engine::types::AddFactRequest {
            content: "kestrel waits for its vector".into(),
            fact_type: FactType::Semantic,
            source_event_id: None,
            scope: Some("user:alice".into()),
            opts: None,
        })
        .await
        .unwrap();
    (server, id)
}

#[tokio::test]
async fn a_waiting_memory_with_a_full_text_match_is_offered_and_a_refused_one_is_not() {
    let (server, waiting) = unembedded(ResponseTemplate::new(503)).await;
    server.read_context("laptop", &start(), None).await;
    let row = &injections(&server, 1).await[0];
    assert_eq!(row.settings["mode"], "hybrid");
    assert_eq!(candidate(row, waiting)["evidence"], "pending");
    assert!(offered(row).contains(&waiting));

    let (server, refused) = unembedded(ResponseTemplate::new(413)).await;
    let deadline = Instant::now() + Duration::from_secs(10);
    while server.engine.embed_queue_status().await.unwrap().failed != 1 {
        assert!(Instant::now() < deadline, "the drain never failed the item");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    server.read_context("laptop", &start(), None).await;
    let row = &injections(&server, 1).await[0];
    let entry = candidate(row, refused);
    assert_eq!(entry["left_out"], "no evidence", "{entry}");
    assert!(entry["evidence"].is_null(), "{entry}");
    assert!(!offered(row).contains(&refused));
}

const ACKNOWLEDGEMENTS: [&str; 8] = [
    "ok",
    "OK.",
    "ok!",
    "Done.",
    "done",
    "Ok ok",
    "Thanks.",
    "All good.",
];

#[tokio::test]
async fn chatter_and_summaries_neither_seed_nor_fill_the_block() {
    let server = TestServer::start().await;
    let remembered = server
        .seed_as(
            Some(PROJECT_HOME),
            "kestrel decision: one lock file per host, never per worker",
            json!({ "machine": "laptop" }),
            FactType::Semantic,
            Some(common::at(-1).parse().unwrap()),
        )
        .await;
    let final_message = event("stop", "final", 0, 1);
    let summary_text = format!(
        "<system-reminder>kestrel continuation {}</system-reminder>",
        "plan ".repeat(600)
    );
    let summary = event("post-compact", "compact", 1, 1)
        .json(|body| body["compact_summary"] = json!(summary_text));
    for capture in [final_message, summary] {
        let response = server.post_event("laptop", &capture).await;
        assert!(response.is(204, Some("stored")), "{response:?}");
    }
    for (i, text) in ACKNOWLEDGEMENTS.iter().enumerate() {
        let capture = event(
            "stop",
            &format!("ack-{i}"),
            2 + i64::try_from(i).unwrap(),
            1,
        )
        .json(|body| body["last_assistant_message"] = json!(text));
        let response = server.post_event("laptop", &capture).await;
        assert!(response.is(204, Some("stored")), "{response:?}");
    }

    // Some acknowledgements have no term in common with the seed. Wait until vector
    // search can return every capture, so the assertion tests selection.
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let status = server.engine.embed_queue_status().await.unwrap();
            assert_eq!(status.failed, 0);
            if status.waiting == 0 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("capture embeddings are ready");

    let facts = server.engine.list_active_facts(None).await.unwrap();
    let captured_id = |matches: &dyn Fn(&str) -> bool| {
        facts
            .iter()
            .find(|f| matches(&f.content))
            .expect("the lifecycle route stored the capture")
            .id
    };
    let final_message = captured_id(&|text| text.contains("Everything is finished"));
    let summary = captured_id(&|text| text == summary_text);
    let acknowledgements = ACKNOWLEDGEMENTS.map(|ack| captured_id(&|text| text == ack));

    let answer = server.read_context("laptop", &start(), None).await;
    let block = answer.block().unwrap();
    let row = &injections(&server, 1).await[0];

    // The seed holds the two newest memories that carry a fact, never the acknowledgements.
    assert_eq!(
        row.settings["seed"]["facts"],
        json!([final_message, remembered])
    );
    assert_eq!(row.settings["caps"]["min_words"], 4);
    // Precondition: the search did return the chatter, so the rule is what keeps it out. The
    // summary never reached ranking (#1237).
    for id in &acknowledgements {
        assert_eq!(candidate(row, *id)["left_out"], "below floor", "{id}");
    }
    assert!(
        !is_candidate(row, summary),
        "a summary is never a candidate"
    );
    assert_eq!(candidate(row, remembered)["left_out"], Value::Null);
    assert_eq!(candidate(row, final_message)["left_out"], Value::Null);
    // The block shows the two, and nothing else.
    assert!(block.contains("one lock file per host"), "{block}");
    assert!(block.contains("Everything is finished"), "{block}");
    for text in ACKNOWLEDGEMENTS {
        // The real Stop fixture ends with this line as part of its retained message.
        let expected = usize::from(text == "done");
        assert_eq!(
            block.matches(&format!("  > {text}\n")).count(),
            expected,
            "{block}"
        );
    }
    assert!(!block.contains("| compaction summary |"), "{block}");
    assert!(!block.contains("system-reminder"), "{block}");
    let shown: Vec<i64> = row
        .items
        .as_array()
        .unwrap()
        .iter()
        .map(|i| i["fact"].as_i64().unwrap())
        .collect();
    assert!(
        shown
            .iter()
            .all(|id| [remembered, final_message].contains(id)),
        "{shown:?}"
    );
}

/// Final messages the block may show, all matching the seed's words.
async fn eligible_messages(server: &TestServer) -> Vec<i64> {
    let mut ids = Vec::new();
    for i in 0..5_i64 {
        ids.push(
            server
                .seed_as(
                    Some(PROJECT_HOME),
                    &format!("kestrel moved the lock file under the state directory {i}"),
                    captured("final_message"),
                    FactType::Episodic,
                    Some(ago(100_000 - i)),
                )
                .await,
        );
    }
    ids
}

/// More matching summaries than the general lane's 60-deep pool, each shorter (so ranked above)
/// than the eligible messages: none reaches ranking, and every eligible message is offered.
#[tokio::test]
async fn compaction_summaries_never_reach_ranking() {
    let server = TestServer::start().await;
    let eligible = eligible_messages(&server).await;
    for i in 0..70_i64 {
        server
            .seed_as(
                Some(PROJECT_HOME),
                &format!("kestrel lock {i}"),
                captured("compaction_summary"),
                FactType::Episodic,
                Some(ago(90_000 - i)),
            )
            .await;
    }
    server.read_context("laptop", &start(), None).await;
    let row = &injections(&server, 1).await[0];
    let candidates = row.candidates.as_array().unwrap();
    assert!(
        candidates.iter().all(|c| c["kind"] != "compaction summary"),
        "{candidates:?}"
    );
    let shown: Vec<i64> = row
        .items
        .as_array()
        .unwrap()
        .iter()
        .map(|i| i["fact"].as_i64().unwrap())
        .collect();
    for id in &eligible {
        assert!(is_candidate(row, *id), "{id} is a candidate");
        assert!(shown.contains(id), "{id} is shown");
    }
    assert_eq!(row.settings["caps"]["retrieved"], json!([20, 60]));
}

/// Sub-floor messages ranked above the eligible ones fill no general slot: all five eligible
/// are candidates, and the 25 are logged with their verdict.
#[tokio::test]
async fn sub_floor_messages_take_no_general_slot() {
    let server = TestServer::start().await;
    let eligible = eligible_messages(&server).await;
    let mut chatter = Vec::new();
    for i in 0..25_i64 {
        chatter.push(
            server
                .seed_as(
                    Some(PROJECT_HOME),
                    &format!("kestrel ok {i}"),
                    captured("final_message"),
                    FactType::Episodic,
                    Some(ago(90_000 - i)),
                )
                .await,
        );
    }
    server.read_context("laptop", &start(), None).await;
    let row = &injections(&server, 1).await[0];
    for id in &eligible {
        assert_eq!(candidate(row, *id)["left_out"], Value::Null, "{id}");
    }
    for id in &chatter {
        assert_eq!(candidate(row, *id)["left_out"], "below floor", "{id}");
    }
}

#[tokio::test]
async fn captured_chatter_cannot_crowd_remembered_memories_out_of_the_candidates() {
    let server = TestServer::start_without_embedder().await;
    for (kind, count) in [("final_message", 40), ("compaction_summary", 30)] {
        for i in 0..count {
            server
                .seed_as(
                    Some(PROJECT_HOME),
                    &format!("kestrel launch window confirmed capture{i}"),
                    captured(kind),
                    FactType::Episodic,
                    Some(ago(10)),
                )
                .await;
        }
    }

    let mut notes = Vec::new();
    for i in 0..5 {
        notes.push(
            server
                .seed_as(
                    Some("user:alice"),
                    &format!("kestrel note {i}"),
                    json!({}),
                    FactType::Semantic,
                    Some(ago(20)),
                )
                .await,
        );
    }
    for i in 0..60 {
        server
            .seed_as(
                Some("user:alice"),
                &format!("albatross filler {i}"),
                json!({}),
                FactType::Semantic,
                Some(ago(20)),
            )
            .await;
    }

    let answer = server.read_context("laptop", &start(), None).await;
    assert!(answer.block().is_some(), "{answer:?}");
    let row = &injections(&server, 1).await[0];
    // The durable lane holds every note; since summaries never reach ranking and the general
    // lane reads 60 deep, the general lane may hold them too (#1237).
    for id in &notes {
        let lanes = candidate(row, *id)["lanes"].clone();
        assert!(
            lanes.as_array().unwrap().contains(&json!("durable")),
            "{id}: {lanes}"
        );
    }
    let items = row.items.as_array().unwrap();
    assert!(items.len() >= notes.len(), "{items:?}");
    let shown_notes = items[..notes.len()]
        .iter()
        .map(|item| item["fact"].as_i64().unwrap())
        .collect::<std::collections::BTreeSet<_>>();
    assert_eq!(shown_notes, notes.into_iter().collect());
}

#[tokio::test]
async fn the_seed_logs_only_the_memories_its_text_holds() {
    let server = TestServer::start_without_embedder().await;
    for (text, age) in [("kestrel one", 30), ("kestrel two", 20)] {
        server
            .seed_as(
                Some(PROJECT_HOME),
                text,
                json!({}),
                FactType::Semantic,
                Some(ago(age)),
            )
            .await;
    }
    let newest = server
        .seed_as(
            Some(PROJECT_HOME),
            &"kestrel ".repeat(250),
            json!({}),
            FactType::Semantic,
            Some(ago(10)),
        )
        .await;

    server.read_context("laptop", &start(), None).await;
    assert_eq!(
        injections(&server, 1).await[0].settings["seed"]["facts"],
        json!([newest])
    );
}

#[tokio::test]
async fn an_own_home_of_chatter_alone_lists_both_homes() {
    let server = TestServer::start().await;
    for (i, text) in ACKNOWLEDGEMENTS.iter().take(3).enumerate() {
        server
            .seed_as(
                Some(PROJECT_HOME),
                text,
                captured("final_message"),
                FactType::Episodic,
                Some(ago(10 - i64::try_from(i).unwrap())),
            )
            .await;
    }
    server
        .seed(
            Some("user:alice"),
            "kestrel user level",
            json!({ "machine": "laptop" }),
        )
        .await;
    let answer = server.read_context("laptop", &start(), None).await;
    let block = answer.block().unwrap();
    let row = &injections(&server, 1).await[0];
    assert_eq!(row.settings["mode"], "listing");
    assert_eq!(row.settings["seed"]["facts"], json!([]));
    assert!(block.contains("user level"), "{block}");
    for text in ACKNOWLEDGEMENTS.iter().take(3) {
        assert!(!block.contains(&format!("  > {text}\n")), "{text}: {block}");
    }
}

/// 930 newer memories that carry no fact sit over the three that do: the read widens past them
/// (inside `newest_facts_where`'s 1,024 rows), seeds from the three, and answers in time.
#[tokio::test]
async fn a_store_of_ineligible_memories_still_finds_the_eligible_seed_in_time() {
    let server = TestServer::start().await;
    let mut eligible = Vec::new();
    for (i, text) in [
        "kestrel moved the lock file under the state directory",
        "kestrel pinned the gateway list to both embedders",
        "kestrel merged the plugin hook and its helper",
    ]
    .iter()
    .enumerate()
    {
        eligible.push(
            server
                .seed_as(
                    Some(PROJECT_HOME),
                    text,
                    captured("final_message"),
                    FactType::Episodic,
                    Some(ago(100_000 - i64::try_from(i).unwrap())),
                )
                .await,
        );
    }
    for i in 0..900_i64 {
        server
            .seed_as(
                Some(PROJECT_HOME),
                ACKNOWLEDGEMENTS[usize::try_from(i).unwrap() % ACKNOWLEDGEMENTS.len()],
                captured("final_message"),
                FactType::Episodic,
                Some(ago(90_000 - i)),
            )
            .await;
    }
    for i in 0..30_i64 {
        server
            .seed_as(
                Some(PROJECT_HOME),
                &format!("kestrel continuation {i} {}", "plan ".repeat(4_000)),
                captured("compaction_summary"),
                FactType::Episodic,
                Some(ago(80_000 - i)),
            )
            .await;
    }
    let answer = server.read_context("laptop", &start(), None).await;
    let row = &injections(&server, 1).await[0];
    eligible.reverse();
    assert_eq!(row.settings["seed"]["facts"], json!(eligible));
    assert!(
        !answer.status_line().contains("timed out"),
        "{}",
        answer.status_line()
    );
    assert!(row.duration_ms < 800, "{} ms", row.duration_ms);
    assert_eq!(row.settings["seed"]["capped"], false, "{}", row.settings);
}

/// More refused memories than the seed read's 1,024-row cap stand above the one it would keep:
/// the row says the read stopped short.
#[tokio::test]
async fn a_seed_cut_by_the_cap_is_logged() {
    let server = TestServer::start().await;
    server
        .seed_as(
            Some(PROJECT_HOME),
            "kestrel moved the lock file under the state directory",
            json!({}),
            FactType::Semantic,
            Some(ago(100_000)),
        )
        .await;
    for i in 0..1_030_i64 {
        server
            .seed_as(
                Some(PROJECT_HOME),
                "ok",
                captured("final_message"),
                FactType::Episodic,
                Some(ago(90_000 - i)),
            )
            .await;
    }
    server.read_context("laptop", &start(), None).await;
    let row = &injections(&server, 1).await[0];
    assert_eq!(row.settings["seed"]["capped"], true, "{}", row.settings);
    assert_eq!(row.settings["seed"]["scanned"], 1_024, "{}", row.settings);
    assert_eq!(row.settings["seed"]["facts"], json!([]), "{}", row.settings);
}

/// The three newest memories share one text: the seed takes the newest of them and the two next
/// texts, which its first read of three rows does not reach.
#[tokio::test]
async fn the_seed_holds_three_different_texts() {
    let server = TestServer::start().await;
    let mut ids = Vec::new();
    for (text, age) in [
        ("kestrel nest on the cliff", 10),
        ("Kestrel nest on the cliff", 20),
        ("kestrel  nest on the cliff", 30),
        ("kestrel hunts at dawn", 40),
        ("kestrel migrates south", 50),
    ] {
        let id = server
            .seed_as(
                Some(PROJECT_HOME),
                text,
                json!({ "machine": "laptop" }),
                FactType::Semantic,
                Some(ago(age)),
            )
            .await;
        ids.push(id);
    }
    server.read_context("laptop", &start(), None).await;
    let row = &injections(&server, 1).await[0];
    assert_eq!(
        row.settings["seed"]["facts"],
        json!([ids[0], ids[3], ids[4]])
    );
    for id in &ids[..3] {
        assert!(is_candidate(row, *id), "{id} is a candidate");
    }
    assert_eq!(row.items.as_array().unwrap().len(), 3);
}

/// Three newer final messages and an older remembered memory of one text, every one at cosine -1
/// from the query: only the seed's exemption can show the remembered one.
#[tokio::test]
async fn a_captured_copy_does_not_hide_the_remembered_one_from_the_seed() {
    let server = TestServer::start().await;
    server
        .mount_embedder(
            ResponseTemplate::new(200)
                .set_body_json(json!({ "data": [{ "embedding": opposite() }] })),
            an_embedding(),
        )
        .await;
    let text = "kestrel moved the lock file under the state directory";
    let remembered = server
        .seed_as(
            Some(PROJECT_HOME),
            text,
            json!({ "machine": "laptop" }),
            FactType::Semantic,
            Some(ago(100)),
        )
        .await;
    let mut newest = 0;
    for age in [30, 20, 10] {
        newest = server
            .seed_as(
                Some(PROJECT_HOME),
                text,
                captured("final_message"),
                FactType::Episodic,
                Some(ago(age)),
            )
            .await;
    }
    server.read_context("laptop", &start(), None).await;
    let row = &injections(&server, 1).await[0];
    assert_eq!(
        row.settings["seed"]["facts"],
        json!([newest, remembered]),
        "one of each kind"
    );
    assert_eq!(offered(row), [remembered]);
}

#[tokio::test]
async fn a_read_embeds_its_seed_once() {
    let server = TestServer::start().await;
    for i in 0..3 {
        server
            .seed(
                Some(PROJECT_HOME),
                &format!("kestrel nest {i}"),
                json!({ "machine": "laptop" }),
            )
            .await;
    }
    let posts = || async {
        server
            .embedder
            .received_requests()
            .await
            .unwrap()
            .iter()
            .filter(|r| r.method == wiremock::http::Method::POST)
            .count()
    };
    let before = posts().await;
    server.read_context("laptop", &start(), None).await;
    assert_eq!(posts().await, before + 1, "both lanes share one embed");
    assert_eq!(injections(&server, 1).await[0].settings["mode"], "hybrid");
}

/// The embed POSTs the mock embedder has received.
async fn embed_posts(server: &TestServer) -> usize {
    server
        .embedder
        .received_requests()
        .await
        .unwrap()
        .iter()
        .filter(|r| r.method == wiremock::http::Method::POST)
        .count()
}

/// The acceptance case of the vector reuse: a second start of the Home, its seed unchanged,
/// sends no embed and still searches hybrid.
#[tokio::test]
async fn a_repeat_start_embeds_zero_times() {
    let server = TestServer::start().await;
    server
        .seed(Some(PROJECT_HOME), "kestrel nests on the cliff", json!({}))
        .await;
    let before = embed_posts(&server).await;
    server
        .read_context("laptop", &start().header("ME-Event-Id", "start-1"), None)
        .await;
    assert_eq!(embed_posts(&server).await, before + 1);
    server
        .read_context("laptop", &start().header("ME-Event-Id", "start-2"), None)
        .await;
    assert_eq!(
        embed_posts(&server).await,
        before + 1,
        "the vector was reused"
    );
    let rows = injections(&server, 2).await;
    let second = rows.iter().find(|r| r.event_id == "start-2").unwrap();
    assert_eq!(second.settings["embed"], "cached", "{}", second.settings);
    assert_eq!(second.settings["mode"], "hybrid", "{}", second.settings);
}

#[tokio::test]
async fn a_new_memory_changes_the_seed_and_embeds_again() {
    let server = TestServer::start().await;
    server
        .seed(Some(PROJECT_HOME), "kestrel nests on the cliff", json!({}))
        .await;
    let before = embed_posts(&server).await;
    server
        .read_context("laptop", &start().header("ME-Event-Id", "start-1"), None)
        .await;
    server
        .seed(Some(PROJECT_HOME), "the falcon hunts at dawn", json!({}))
        .await;
    server
        .read_context("laptop", &start().header("ME-Event-Id", "start-2"), None)
        .await;
    assert_eq!(
        embed_posts(&server).await,
        before + 2,
        "the new seed was embedded"
    );
    let rows = injections(&server, 2).await;
    let second = rows.iter().find(|r| r.event_id == "start-2").unwrap();
    assert_eq!(second.settings["embed"], "sent", "{}", second.settings);
}

/// The starts `fixtures`, all at once, each in its own task: every answer with what it took.
async fn concurrent_starts(
    server: &std::sync::Arc<TestServer>,
    fixtures: Vec<common::Fixture>,
) -> Vec<(common::Context, Duration)> {
    let mut reads = tokio::task::JoinSet::new();
    for fixture in fixtures {
        let server = std::sync::Arc::clone(server);
        reads.spawn(async move {
            let began = Instant::now();
            let answer = server.read_context("laptop", &fixture, None).await;
            (answer, began.elapsed())
        });
    }
    reads.join_all().await
}

/// The acceptance case of coalescing: eight starts of one Home share one retrieval and one
/// embed, and every one answers hybrid inside the budget.
#[tokio::test(flavor = "multi_thread")]
async fn concurrent_starts_of_one_home_share_one_retrieval_inside_the_deadline() {
    let server = std::sync::Arc::new(TestServer::start().await);
    server
        .seed(Some(PROJECT_HOME), "kestrel nests on the cliff", json!({}))
        .await;
    let (query, posts) = one_at_a_time_embedder(Duration::from_millis(350));
    server.mount_embedder(query, an_embedding()).await;
    let fixtures = (0..8)
        .map(|i| start().header("ME-Event-Id", &format!("start-{i}")))
        .collect();
    for (answer, took) in concurrent_starts(&server, fixtures).await {
        assert!(
            !answer.status_line().contains("timed out"),
            "{}",
            answer.status_line()
        );
        assert!(took < Duration::from_millis(1_000), "{took:?}");
    }
    assert_eq!(
        posts.load(std::sync::atomic::Ordering::SeqCst),
        1,
        "one embed"
    );
    let rows = injections(&server, 8).await;
    assert!(
        rows.iter().all(|r| r.settings["mode"] == "hybrid"),
        "{rows:?}"
    );
    let joined = rows
        .iter()
        .filter(|r| r.settings["coalesced"] == true)
        .count();
    assert_eq!(joined, 7, "{rows:?}");
}

/// Four Homes start at once: each runs its own retrieval; the embed slot serves one and the
/// other three degrade at once instead of queueing past the deadline.
#[tokio::test(flavor = "multi_thread")]
async fn concurrent_starts_of_distinct_homes_answer_inside_the_deadline() {
    let server = std::sync::Arc::new(TestServer::start().await);
    let (query, _) = one_at_a_time_embedder(Duration::from_millis(350));
    let mut fixtures = Vec::new();
    for i in 0..4 {
        let home = format!("user:alice/project:example.com%2Fexample%2Fproj{i}");
        server
            .seed(
                Some(&home),
                &format!("kestrel nests on cliff {i}"),
                json!({}),
            )
            .await;
        fixtures.push(
            keyless(start())
                .header(
                    "ME-Project-Upstream-Url",
                    &format!("https://example.com/example/proj{i}.git"),
                )
                .header("ME-Event-Id", &format!("start-{i}")),
        );
    }
    server.mount_embedder(query, an_embedding()).await;
    for (answer, _) in concurrent_starts(&server, fixtures).await {
        assert!(
            !answer.status_line().contains("timed out"),
            "{}",
            answer.status_line()
        );
    }
    let rows = injections(&server, 4).await;
    let sent = rows
        .iter()
        .filter(|r| r.settings["embed"] == "sent")
        .count();
    let busy: Vec<_> = rows
        .iter()
        .filter(|r| r.settings["embed"] == "busy")
        .collect();
    assert_eq!(sent, 1, "{rows:?}");
    assert_eq!(busy.len(), 3, "{rows:?}");
    assert!(
        busy.iter()
            .all(|r| r.settings["degraded"] == "embedder slow"),
        "{busy:?}"
    );
}

/// Sixteen starts of one Home over a single read connection that slow searches hold: every one
/// answers, none `timed out`.
#[tokio::test(flavor = "multi_thread")]
async fn a_burst_on_a_saturated_read_pool_answers_every_start() {
    let server = std::sync::Arc::new(TestServer::start_with_read_pool(1).await);
    let birds = "kestrel falcon merlin hobby osprey harrier buzzard eagle owl kite raven rook crow \
                 jay magpie swift swallow martin wren robin";
    server.seed(Some(PROJECT_HOME), birds, json!({})).await;
    let template = server
        .seed(
            Some("user:alice"),
            &format!("{birds} at the user level"),
            json!({}),
        )
        .await;
    server.slow_scans(template, Duration::from_millis(50));
    let fixtures = (0..16)
        .map(|i| start().header("ME-Event-Id", &format!("start-{i}")))
        .collect();
    for (answer, _) in concurrent_starts(&server, fixtures).await {
        assert!(
            !answer.status_line().contains("timed out"),
            "{}",
            answer.status_line()
        );
    }
}

/// A fact forgotten while a flight runs, after it was read, is never served to a read that
/// joined the flight.
#[tokio::test(flavor = "multi_thread")]
async fn a_joiner_never_serves_a_fact_forgotten_during_the_flight() {
    let server = TestServer::start().await;
    let forgotten = server
        .seed(Some(PROJECT_HOME), "kestrel nests on the cliff", json!({}))
        .await;
    // The query's embedding is held back until the fact is forgotten, so the flight does not end
    // before that, short of the embed's own limit (#1409).
    let asked = std::sync::Arc::new(tokio::sync::Notify::new());
    let (release, held) = std::sync::mpsc::channel::<()>();
    let (arrived, held) = (std::sync::Arc::clone(&asked), std::sync::Mutex::new(held));
    let query = move |_: &wiremock::Request| {
        arrived.notify_one();
        let _ = held.lock().unwrap().recv();
        an_embedding()
    };
    server.mount_embedder(query, an_embedding()).await;
    let leader = start().header("ME-Event-Id", "leader");
    let joiner = start().header("ME-Event-Id", "joiner");
    let forget = async {
        // Time for the search to read the fact and for the joiner to board; neither can be seen from
        // here. The embed's limit leaves as much again for the rest.
        tokio::time::sleep(Duration::from_millis(CONTEXT_EMBED_MS / 2)).await;
        server.sql(&format!(
            "UPDATE facts SET t_expired = '{}' WHERE id = {forgotten}",
            memory_engine::types::Timestamp::now().to_rfc3339()
        ));
        drop(release);
    };
    tokio::join!(server.read_context("laptop", &leader, None), async {
        // The leader's flight runs once it asks for its embedding.
        asked.notified().await;
        tokio::join!(server.read_context("laptop", &joiner, None), forget);
    });
    let rows = injections(&server, 2).await;
    let joiner_row = rows.iter().find(|r| r.event_id == "joiner").unwrap();
    assert_eq!(
        joiner_row.settings["coalesced"], true,
        "{}",
        joiner_row.settings
    );
    for row in &rows {
        assert!(
            row.items
                .as_array()
                .unwrap()
                .iter()
                .all(|i| i["fact"] != forgotten),
            "{}: {}",
            row.event_id,
            row.items
        );
    }
}

/// One read connection, held by start A's slow scans past its deadline: once A has answered,
/// start B finds the connection free, because A's cut build stopped its SQL (#1266).
///
/// Three tries, each on a store of its own (#1409). On a busy machine the 500 ms between the build
/// deadline and the answer, and the time B's first read may take, are too short now and then: that
/// says nothing of the connection. One prompt return does: A's scan, had it gone on, would still
/// hold it, unless it had not begun or A answered so late that it was over; no mark shows either.
#[tokio::test(flavor = "multi_thread")]
async fn a_build_cut_at_its_deadline_gives_its_read_connection_back() {
    let mut late = Vec::new();
    for _ in 0..3 {
        match connection_after_a_cut_build().await {
            Ok(()) => return,
            Err(seen) => late.push(seen),
        }
    }
    panic!("the connection never came back at once: {late:#?}");
}

/// Start A, cut at its build deadline while its scan runs, then start B: `Err` says what the rows
/// show when B's first read did not end by itself.
async fn connection_after_a_cut_build() -> Result<(), String> {
    let server = TestServer::start_with_read_pool(1).await;
    let birds = "kestrel falcon merlin hobby osprey harrier buzzard eagle owl kite raven rook crow \
                 jay magpie swift swallow martin wren robin";
    server.seed(Some(PROJECT_HOME), birds, json!({})).await;
    let template = server
        .seed(
            Some("user:alice"),
            &format!("{birds} at the user level"),
            json!({}),
        )
        .await;
    server.slow_scans(template, Duration::from_millis(BUILD_MS + 1_150));
    server
        .seed(
            Some("unscoped:laptop"),
            "the bucket's own memory",
            json!({}),
        )
        .await;

    let a = start().header("ME-Event-Id", "start-a");
    server.read_context("laptop", &a, None).await;
    let b = keyless(start()).header("ME-Event-Id", "start-b");
    server.read_context("laptop", &b, None).await;

    let rows = injections(&server, 2).await;
    let a = rows.iter().find(|r| r.event_id == "start-a").unwrap();
    let b = rows.iter().find(|r| r.event_id == "start-b").unwrap();
    // The tripwire: A had read its seed, which the scan follows, and was cut at its deadline. Were it
    // not, a synchronous call would be blocking the build, not the late polling #1266 fixes.
    let ended = &a.settings["ended_ms"];
    let cut = ended["seed"].is_u64() && ended["build"].is_null() && a.duration_ms < BUDGET_MS;
    let held = b.settings["ended_ms"]["held"].as_u64().unwrap();
    if cut && held < HELD_MS {
        Ok(())
    } else {
        Err(format!("A {} ms, {ended}; B held {held}", a.duration_ms))
    }
}
