//! `bootstrap --server-url` (#1172): the built command against the server's own router, and against a
//! stub for each answer the route can give.

use std::path::{Path, PathBuf};
use std::process::Output;
use std::sync::Arc;

use assert_cmd::Command;
use memory_engine::MemoryEngine;
use memory_engine::types::EraseTarget;
use memory_engine_mcp::auth::TokenTable;
use memory_engine_mcp::home::User;
use memory_engine_mcp::http;
use memory_engine_mcp::server::MemoryMcpServer;
use serde_json::{Value, json};
use tempfile::TempDir;
use tokio::sync::oneshot;
use wiremock::matchers::{header, method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

const HOST: &str = "https://example.com/alice";

fn git(dir: &Path, args: &[&str]) {
    let done = std::process::Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(["-c", "user.name=t", "-c", "user.email=t@example.com"])
        .args(["-c", "commit.gpgsign=false"])
        .args(args)
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .output()
        .unwrap();
    assert!(done.status.success(), "git {args:?}: {done:?}");
}

/// A home with the plugin's token file, projects and their logs.
struct Machine {
    dir: TempDir,
    token: String,
}

impl Machine {
    fn new() -> Self {
        let dir = TempDir::new().unwrap();
        let token = format!("me_{}", "Ab3".repeat(11).get(..32).unwrap());
        let secrets = dir.path().join(".config/memory-engine/secrets");
        std::fs::create_dir_all(&secrets).unwrap();
        std::fs::write(secrets.join("token"), format!("{token}\n")).unwrap();
        std::fs::create_dir_all(dir.path().join("logs")).unwrap();
        Self { dir, token }
    }

    fn path(&self, path: &str) -> PathBuf {
        self.dir.path().canonicalize().unwrap().join(path)
    }

    /// A repository at `dev/<name>` whose origin is on `example.com`.
    fn repository(&self, name: &str) -> PathBuf {
        let repo = self.path(&format!("dev/{name}"));
        std::fs::create_dir_all(&repo).unwrap();
        git(&repo, &["init", "-q"]);
        git(&repo, &["commit", "-q", "--allow-empty", "-m", "one"]);
        git(
            &repo,
            &["remote", "add", "origin", &format!("{HOST}/{name}.git")],
        );
        repo
    }

    /// A log of one turn whose final message is `answer`, in `logs/<folder>/<session>.jsonl`.
    fn log(&self, folder: &str, session: &str, cwd: &Path, answer: &str) {
        let entry = |uuid: &str, secs: u8, kind: &str, message: Value| {
            json!({
                "type": kind, "sessionId": session, "uuid": format!("{session}-{uuid}"),
                "cwd": cwd, "timestamp": format!("2026-03-19T10:00:{secs:02}.000Z"),
                "isSidechain": false, "version": "2.1.296", "message": message,
            })
        };
        let text = [
            entry(
                "a",
                0,
                "user",
                json!({ "role": "user", "content": "please go on with it now" }),
            ),
            entry(
                "b",
                5,
                "assistant",
                json!({
                    "id": format!("m-{session}"), "role": "assistant", "stop_reason": "end_turn",
                    "content": [{ "type": "text", "text": answer }],
                }),
            ),
        ]
        .map(|entry| entry.to_string() + "\n")
        .concat();
        let dir = self.path(&format!("logs/{folder}"));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join(format!("{session}.jsonl")), text).unwrap();
    }

    fn send(&self, url: &str, args: &[&str]) -> Output {
        self.send_as("json", url, args)
    }

    fn send_as(&self, format: &str, url: &str, args: &[&str]) -> Output {
        let mut cmd = Command::cargo_bin("memory-engine-cli").unwrap();
        for (name, _) in std::env::vars_os() {
            if name.to_string_lossy().starts_with("MEMORY_ENGINE_") {
                cmd.env_remove(name);
            }
        }
        cmd.env("HOME", self.dir.path())
            .args(["--format", format, "bootstrap", "--server-url", url])
            .arg("--jsonl-dir")
            .arg(self.path("logs"))
            .args(args)
            .output()
            .unwrap()
    }
}

fn report(output: &Output) -> Value {
    serde_json::from_slice(&output.stdout).unwrap_or_else(|e| panic!("{e}: {output:?}"))
}

fn said(output: &Output) -> String {
    String::from_utf8_lossy(&output.stderr).into_owned()
}

/// The server's own router over a store file, as `main` serves it.
struct Server {
    url: String,
    engine: Arc<MemoryEngine>,
    stop: oneshot::Sender<()>,
    task: tokio::task::JoinHandle<std::io::Result<()>>,
}

impl Server {
    async fn start(machine: &Machine, name: &str, db: &Path) -> Self {
        use sha2::Digest as _;
        let hash = sha2::Sha256::digest(machine.token.as_bytes())
            .iter()
            .fold(String::new(), |hex, byte| format!("{hex}{byte:02x}"));
        let file = machine.path("tokens");
        std::fs::write(&file, format!("{name} {hash}\n")).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o600)).unwrap();
        }
        let engine = MemoryEngine::builder(4)
            .machines([name.to_owned()])
            .denylist(Vec::new())
            .path(db)
            .build()
            .unwrap();
        let engine = Arc::new(engine);
        let server = MemoryMcpServer::new(Arc::clone(&engine), None, User::parse("alice").unwrap());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let (stop, stopped) = oneshot::channel();
        let tokens = TokenTable::load(&file).unwrap();
        let task = tokio::spawn(http::serve(
            listener,
            server,
            tokens,
            Vec::new(),
            None,
            async move {
                let _ = stopped.await;
            },
        ));
        Self {
            url,
            engine,
            stop,
            task,
        }
    }

    async fn stop(self) {
        self.stop.send(()).unwrap();
        self.task.await.unwrap().unwrap();
    }

    /// The texts of the memories filed at `home`.
    async fn memories(&self, home: &str) -> Vec<String> {
        let Some(scope) = self.engine.resolve_scope_path(home) else {
            return Vec::new();
        };
        let facts = self.engine.list_active_facts(None).await.unwrap();
        facts
            .into_iter()
            .filter(|f| f.scope_id == scope)
            .map(|f| f.content)
            .collect()
    }
}

/// What `recall` answers a session of the project `name`, or of none.
async fn recall(server: &Server, machine: &Machine, name: &str, query: &str) -> String {
    let answer = reqwest::Client::new()
        .post(format!("{}/mcp", server.url))
        .bearer_auth(&machine.token)
        .header("Content-Type", "application/json")
        .header("Accept", "application/json, text/event-stream")
        .header("MCP-Protocol-Version", "2025-06-18")
        .header("ME-Project-Origin-Url", format!("{HOST}/{name}.git"))
        .body(
            json!({
                "jsonrpc": "2.0", "id": 1, "method": "tools/call",
                "params": { "name": "recall", "arguments": { "query": query } },
            })
            .to_string(),
        )
        .send()
        .await
        .unwrap();
    assert_eq!(answer.status(), 200);
    answer.text().await.unwrap()
}

/// The live event `kind` of `session`, as the plugin sends it.
async fn live(server: &Server, machine: &Machine, session: &str, at: &str, body: Value) {
    let mut event = json!({ "session_id": session, "cwd": "/x", "transcript_path": "/x" });
    event
        .as_object_mut()
        .unwrap()
        .extend(body.as_object().unwrap().clone());
    let answer = reqwest::Client::new()
        .post(format!("{}/lifecycle/events", server.url))
        .bearer_auth(&machine.token)
        .header("ME-Event-Id", at.replace(['T', 'Z', ':'], "-") + session)
        .header("ME-Event-Time", at)
        .header("ME-Event-Seq", "000000")
        .header("ME-Harness", "claude-code")
        .header("ME-Client-Version", "0.5.1")
        .header("ME-Project-Origin-Url", format!("{HOST}/one.git"))
        .body(event.to_string())
        .send()
        .await
        .unwrap();
    assert_eq!(answer.status(), 204);
}

fn home(project: &str) -> String {
    format!("user:alice/project:example.com%2Falice%2F{project}")
}

#[tokio::test(flavor = "multi_thread")]
async fn the_cli_files_each_log_under_its_project_and_a_second_run_adds_nothing() {
    let machine = Machine::new();
    let (one, two) = (machine.repository("one"), machine.repository("two"));
    machine.log("p1", "s1", &one, "The first project builds with ninja.");
    machine.log(
        "p2",
        "s2",
        &two.join(".worktrees/gone"),
        "The second project uses make.",
    );
    let db = machine.path("server.db");
    let server = Server::start(&machine, "laptop", &db).await;

    let preview = machine.send(&server.url, &["--dry-run"]);
    assert!(preview.status.success(), "{}", said(&preview));
    let preview = report(&preview);
    assert_eq!(preview["totals"]["memories"], 2, "{preview}");
    assert!(
        preview["files"][0]["report"]["event_sample"].is_array(),
        "{preview}"
    );
    assert_eq!(
        server.engine.list_active_facts(None).await.unwrap().len(),
        0
    );

    let run = machine.send(&server.url, &[]);
    assert!(run.status.success(), "{}", said(&run));
    assert_eq!(report(&run)["totals"]["memories"], 2);
    assert_eq!(
        server.memories(&home("one")).await,
        ["The first project builds with ninja."]
    );
    assert_eq!(
        server.memories(&home("two")).await,
        ["The second project uses make."]
    );

    let found = recall(&server, &machine, "one", "project ninja").await;
    assert!(found.contains("builds with ninja"), "{found}");
    let elsewhere = recall(&server, &machine, "two", "project ninja").await;
    assert!(!elsewhere.contains("builds with ninja"), "{elsewhere}");

    let again = report(&machine.send(&server.url, &[]));
    assert_eq!(again["totals"]["memories"], 0, "{again}");
    assert_eq!(again["totals"]["unchanged"], 2, "{again}");
    for text in [preview.to_string(), said(&run), again.to_string()] {
        assert!(!text.contains(&machine.token), "the token is shown");
    }
    server.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_session_captured_live_is_not_imported_twice() {
    let machine = Machine::new();
    machine.log(
        "p1",
        "s1",
        &machine.repository("one"),
        "The project builds with ninja.",
    );
    let server = Server::start(&machine, "laptop", &machine.path("server.db")).await;
    let prompt =
        json!({ "hook_event_name": "UserPromptSubmit", "prompt": "please go on with it now" });
    live(&server, &machine, "s1", "2026-03-19T10:00:00Z", prompt).await;
    let stop = json!({
        "hook_event_name": "Stop", "stop_hook_active": false,
        "last_assistant_message": "The project builds with ninja.",
    });
    live(&server, &machine, "s1", "2026-03-19T10:00:05Z", stop).await;
    assert_eq!(server.memories(&home("one")).await.len(), 1);

    let run = report(&machine.send(&server.url, &[]));
    assert_eq!(run["totals"]["memories"], 0, "{run}");
    assert_eq!(run["totals"]["held_already"], 2, "{run}");
    assert_eq!(server.memories(&home("one")).await.len(), 1);
    server.stop().await;
}

/// D12: a store that `bootstrap --db` filled, then opened by a server. The upload makes its own
/// memories beside the first ones, and `erase --machine bootstrap` removes the first ones alone.
#[tokio::test(flavor = "multi_thread")]
async fn an_upload_after_a_bootstrap_of_the_same_store() {
    let machine = Machine::new();
    machine.log(
        "p1",
        "s1",
        &machine.repository("one"),
        "The project builds with ninja.",
    );
    let db = machine.path("server.db");
    let config = memory_engine::BootstrapConfig {
        scope: None,
        denylist: Vec::new(),
        reprocess: false,
        dry_run: false,
    };
    let mut engine = MemoryEngine::builder(4).path(&db).build().unwrap();
    engine
        .bootstrap_directory(&machine.path("logs"), &config)
        .await
        .unwrap();
    engine.close().await.unwrap();

    let named = Server::start(&machine, "bootstrap", &db).await;
    let refused = machine.send(&named.url, &[]);
    assert!(!refused.status.success());
    assert!(
        said(&refused).contains("another name"),
        "{}",
        said(&refused)
    );
    named.stop().await;

    let server = Server::start(&machine, "laptop", &db).await;
    let run = report(&machine.send(&server.url, &[]));
    assert_eq!(run["totals"]["memories"], 1, "{run}");
    assert_eq!(
        server.engine.list_active_facts(None).await.unwrap().len(),
        2
    );
    server.stop().await;

    let mut engine = MemoryEngine::builder(4).path(&db).build().unwrap();
    engine
        .erase(&EraseTarget::Machine("bootstrap".into()))
        .await
        .unwrap();
    let left = engine.list_active_facts(None).await.unwrap();
    assert_eq!(left.len(), 1);
    assert_eq!(left[0].metadata["machine"], "laptop");
    engine.close().await.unwrap();
}

/// A stub of the route that gives `answer` to every upload.
async fn stub(answer: ResponseTemplate) -> MockServer {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/backfill/uploads"))
        .respond_with(answer)
        .mount(&server)
        .await;
    server
}

fn shown() -> Value {
    json!({
        "preview": "0".repeat(64), "machine": "laptop",
        "project": { "home": "user:alice", "key": "example.com/alice/one", "dropped": {} },
        "facts": { "created": 1 }, "events": { "stored": 2, "duplicate": 0, "live_overlap": 0 },
        "redaction": { "found": 0 },
    })
}

#[tokio::test(flavor = "multi_thread")]
async fn a_refused_file_lets_the_others_go_on_and_a_refused_run_stops() {
    let machine = Machine::new();
    let repo = machine.repository("one");
    machine.log("p1", "s1", &repo, "One.");
    machine.log("p1", "s2", &repo, "Two.");
    for (status, body, ok, words) in [
        (409, shown(), true, "other content"),
        (
            413,
            json!({ "error": "over the limit" }),
            true,
            "over the limit",
        ),
        (422, json!({ "error": "no session" }), true, "no session"),
        (
            400,
            json!({ "error": "me-backfill-kind" }),
            false,
            "me-backfill-kind",
        ),
        (401, json!(null), false, "does not know this token"),
        (
            503,
            json!({ "error": "ME_REDACT_DENYLIST_FILE is not set" }),
            false,
            "an empty one is enough",
        ),
    ] {
        let server = stub(ResponseTemplate::new(status).set_body_json(body)).await;
        let run = machine.send(&server.uri(), &[]);
        assert_eq!(run.status.success(), ok, "{status}: {}", said(&run));
        let all = said(&run) + &String::from_utf8_lossy(&run.stdout);
        assert!(all.contains(words), "{status}: {all}");
        let totals = &report(&run)["totals"];
        let (refused, not_sent) = if ok { (2, 0) } else { (0, 2) };
        assert_eq!(totals["refused"], refused, "{status}: {totals}");
        assert_eq!(totals["not_sent"], not_sent, "{status}: {totals}");
    }
    let nobody = machine.send("http://127.0.0.1:1", &[]);
    assert!(!nobody.status.success());
    assert!(said(&nobody).contains("no answer"), "{}", said(&nobody));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_changed_store_gets_a_new_dry_run_and_a_busy_one_is_asked_again() {
    let machine = Machine::new();
    machine.log("p1", "s1", &machine.repository("one"), "One.");
    let server = MockServer::start().await;
    let route = || Mock::given(method("POST")).and(path("/backfill/uploads"));
    // The first request finds the slot taken; the first write finds another store.
    route()
        .respond_with(ResponseTemplate::new(503).set_body_json(json!({ "error": "busy" })))
        .up_to_n_times(1)
        .with_priority(1)
        .mount(&server)
        .await;
    route()
        .and(header("ME-Backfill-Mode", "write"))
        .respond_with(ResponseTemplate::new(412).set_body_json(json!({ "error": "changed" })))
        .up_to_n_times(1)
        .with_priority(2)
        .mount(&server)
        .await;
    route()
        .respond_with(ResponseTemplate::new(200).set_body_json(shown()))
        .with_priority(3)
        .mount(&server)
        .await;
    let run = machine.send(&server.uri(), &[]);
    assert!(run.status.success(), "{}", said(&run));
    assert_eq!(report(&run)["totals"]["memories"], 1);
    let modes: Vec<String> = server
        .received_requests()
        .await
        .unwrap()
        .iter()
        .map(|r| r.headers["ME-Backfill-Mode"].to_str().unwrap().to_owned())
        .collect();
    assert_eq!(modes, ["dry-run", "dry-run", "write", "dry-run", "write"]);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_dropped_fact_stops_the_write_of_its_file() {
    let machine = Machine::new();
    machine.log("p1", "s1", &machine.repository("one"), "One.");
    let mut answer = shown();
    answer["project"]["dropped"] = json!({ "origin_url": "too_long" });
    let server = stub(ResponseTemplate::new(200).set_body_json(answer)).await;
    let run = report(&machine.send(&server.uri(), &[]));
    assert_eq!(run["totals"]["refused"], 1, "{run}");
    assert!(
        run["files"][0]["why"]
            .as_str()
            .unwrap()
            .contains("origin_url")
    );
    assert_eq!(
        server.received_requests().await.unwrap().len(),
        1,
        "no write"
    );
}

/// Only the server knows which remotes it can use. When it has no key for one, the dev root decides,
/// so the write asks for it instead of filing the log where live sessions are not.
#[tokio::test(flavor = "multi_thread")]
async fn a_remote_the_server_cannot_use_is_not_written_without_the_dev_root() {
    let machine = Machine::new();
    let repo = machine.repository("one");
    git(
        &repo,
        &[
            "remote",
            "set-url",
            "origin",
            "https://example.com:port/one.git",
        ],
    );
    machine.log("p1", "s1", &repo, "One.");
    let server = Server::start(&machine, "laptop", &machine.path("server.db")).await;
    let run = report(&machine.send(&server.url, &[]));
    assert_eq!(run["totals"]["refused"], 1, "{run}");
    assert!(
        run["files"][0]["why"]
            .as_str()
            .unwrap()
            .contains("--dev-root")
    );
    assert_eq!(
        server.engine.list_active_facts(None).await.unwrap().len(),
        0
    );
    let dev = machine.path("dev");
    let run = report(&machine.send(&server.url, &["--dev-root", dev.to_str().unwrap()]));
    assert_eq!(run["totals"]["memories"], 1, "{run}");
    assert_eq!(
        server.memories("user:alice/project:laptop%3Aone").await,
        ["One."]
    );
    server.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_secret_in_a_path_is_not_shown() {
    let machine = Machine::new();
    let key = format!("AKIA{}", "IOSFODNN7EXAMPLE");
    machine.log(&key, "s1", &machine.path(&format!("dev/{key}")), "One.");
    let run = machine.send("http://127.0.0.1:1", &[]);
    let all = said(&run) + &String::from_utf8_lossy(&run.stdout);
    assert_eq!(report(&run)["totals"]["left_out"], 1, "{all}");
    assert!(
        all.contains("[REDACTED:aws-access-key]") && !all.contains(&key),
        "{all}"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_gone_folder_is_left_out_and_project_names_it_for_the_whole_run() {
    let machine = Machine::new();
    machine.log("p1", "s1", &machine.path("dev/away"), "One.");
    let server = stub(ResponseTemplate::new(200).set_body_json(shown())).await;
    let run = report(&machine.send(&server.uri(), &[]));
    assert_eq!(run["totals"]["left_out"], 1, "{run}");
    assert_eq!(run["files"][0]["cwd"], json!(machine.path("dev/away")));
    assert_eq!(server.received_requests().await.unwrap().len(), 0);

    let moved = machine.repository("moved");
    let run = machine.send(&server.uri(), &["--project", moved.to_str().unwrap()]);
    assert_eq!(report(&run)["totals"]["memories"], 1, "{}", said(&run));
    let sent = server.received_requests().await.unwrap();
    assert_eq!(
        sent[0].headers["ME-Project-Origin-Url"],
        format!("{HOST}/moved.git")
    );
    assert!(!sent[0].headers.contains_key("ME-Project-Branch"));
}

/// A folder without a remote is filed by the plugin's dev root, so the write asks for it before it
/// sends anything.
#[tokio::test(flavor = "multi_thread")]
async fn a_plain_folder_needs_the_dev_root() {
    let machine = Machine::new();
    let plain = machine.path("dev/notes");
    std::fs::create_dir_all(&plain).unwrap();
    machine.log("p1", "s1", &plain, "One.");
    let server = stub(ResponseTemplate::new(200).set_body_json(shown())).await;
    let run = machine.send(&server.uri(), &[]);
    assert!(!run.status.success());
    assert!(said(&run).contains("--dev-root"), "{}", said(&run));
    assert_eq!(server.received_requests().await.unwrap().len(), 0);
    assert!(machine.send(&server.uri(), &["--dry-run"]).status.success());
    assert!(
        machine
            .send(&server.uri(), &["--no-dev-root"])
            .status
            .success()
    );
    let run = machine.send(&server.uri(), &["--dev-root", "/home/alice/dev"]);
    assert!(run.status.success(), "{}", said(&run));
    let sent = server.received_requests().await.unwrap();
    assert!(!sent[1].headers.contains_key("ME-Project-Dev-Root"));
    assert_eq!(
        sent.last().unwrap().headers["ME-Project-Dev-Root"],
        "/home/alice/dev"
    );
}

/// The server skips an activity log, and the command names it (#1383).
#[tokio::test(flavor = "multi_thread")]
async fn an_activity_log_is_named_and_not_stored() {
    let machine = Machine::new();
    machine.log("p1", "s1", &machine.repository("one"), "One.");
    let memory = machine.path("logs/p1/memory");
    std::fs::create_dir(&memory).unwrap();
    std::fs::write(memory.join("rule.md"), "Tabs, not spaces.\n").unwrap();
    std::fs::write(
        memory.join("activity.md"),
        "# activity\n\n- [2026-03-19 10:00 UTC] (5c0b84dc) Created a.md in b\n",
    )
    .unwrap();
    let server = Server::start(&machine, "laptop", &machine.path("server.db")).await;
    let args = ["--memory-dir", memory.to_str().unwrap()];
    let run = machine.send_as("table", &server.url, &args);
    let shown = String::from_utf8_lossy(&run.stdout);
    let named = "activity.md: skipped, a log of dated entries";
    assert!(shown.contains(named), "{shown}{}", said(&run));
    let stored: Vec<String> = server
        .engine
        .list_active_facts(None)
        .await
        .unwrap()
        .into_iter()
        .map(|fact| fact.content)
        .collect();
    assert!(
        stored.iter().any(|text| text == "Tabs, not spaces."),
        "{stored:?}"
    );
    assert!(
        !stored.iter().any(|text| text.contains("Created a.md")),
        "{stored:?}"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_memory_file_goes_with_its_transcripts() {
    let machine = Machine::new();
    machine.log("p1", "s1", &machine.repository("one"), "One.");
    std::fs::create_dir(machine.path("logs/p1/memory")).unwrap();
    std::fs::write(
        machine.path("logs/p1/memory/rule.md"),
        "Tabs, not spaces.\n",
    )
    .unwrap();
    let server = stub(ResponseTemplate::new(200).set_body_json(shown())).await;
    let memory = machine.path("logs/p1/memory");
    let run = machine.send(
        &server.uri(),
        &["--dry-run", "--memory-dir", memory.to_str().unwrap()],
    );
    assert_eq!(report(&run)["totals"]["files"], 2, "{}", said(&run));
    let sent = server.received_requests().await.unwrap();
    assert_eq!(sent[1].headers["ME-Backfill-Kind"], "memory-file");
    assert_eq!(
        sent[1].headers["ME-Project-Origin-Url"],
        format!("{HOST}/one.git")
    );
    assert!(sent[1].headers.contains_key("ME-Backfill-Mtime"));
}

#[test]
fn clear_text_to_another_host_is_said_and_a_bad_address_is_refused() {
    let machine = Machine::new();
    let run = machine.send("http://memory.example.net", &["--dry-run"]);
    assert!(said(&run).contains("in clear"), "{}", said(&run));
    for url in [
        "memory.example.net",
        "ftp://x",
        "https://bob:pw@memory.example.net",
    ] {
        let run = machine.send(url, &["--dry-run"]);
        assert!(!run.status.success(), "{url}");
        assert!(!said(&run).contains("pw@"), "{}", said(&run));
    }
    assert!(
        !machine
            .send("https://x", &["--scope", "a"])
            .status
            .success()
    );
}
