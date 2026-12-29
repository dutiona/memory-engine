//! `POST /backfill/uploads` (#1026), driven with the checked-in synthetic Claude Code transcripts
//! and native memory files.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::time::Duration;

use axum::body::Bytes;
use memory_engine::types::{EraseReport, EraseTarget};
use memory_engine_mcp::adapters::claude_code::{claude_mem, claude_memory};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

mod common;

use common::{ServerProcess, TestServer, fixture, holds, store_bytes, token};

const SESSION: &str = "52c6c7b7-c890-43ec-81a5-a1cf99d3cc84";
const SOURCE: &str = "projects/-work-fixture-p/52c6c7b7-c890-43ec-81a5-a1cf99d3cc84.jsonl";
const DENYLIST_VARIABLE: &str = "ME_REDACT_DENYLIST_FILE";

/// The main session file.
fn transcript() -> Vec<u8> {
    std::fs::read(fixtures_dir().join(format!(
        "claude-code-transcripts/-work-fixture-p/{SESSION}.jsonl"
    )))
    .unwrap()
}

/// The resumed session's file (#1173).
const RESUMED: &str = "e3b7a1c4-5d2f-4a86-9c1e-7f40b2d8a915";

fn resumed() -> Vec<u8> {
    std::fs::read(fixtures_dir().join(format!(
        "claude-code-transcripts/-work-fixture-p/{RESUMED}.jsonl"
    )))
    .unwrap()
}

/// The subagent file of the main session.
fn subagent() -> Vec<u8> {
    std::fs::read(fixtures_dir().join(format!(
        "claude-code-transcripts/-work-fixture-p/{SESSION}/subagents/agent-a3c91f2.jsonl"
    )))
    .unwrap()
}

fn memory_file(name: &str) -> Vec<u8> {
    std::fs::read(fixtures_dir().join("claude-code-memory").join(name)).unwrap()
}

/// One upload: its headers and its body. Each builder method changes a copy.
#[derive(Clone)]
struct Upload {
    headers: Vec<(String, String)>,
    /// Shared, so a large one is held once however often it is sent.
    body: Bytes,
}

impl Upload {
    /// A dry run of the main session file, with the project facts of its manifest row.
    fn transcript() -> Self {
        Self::of("transcript", SOURCE, transcript())
    }

    /// A dry run of the resumed session's file.
    fn resumed() -> Self {
        Self::of(
            "transcript",
            &format!("projects/-work-fixture-p/{RESUMED}.jsonl"),
            resumed(),
        )
    }

    /// A dry run of the memory file `name`, copied at `mtime`.
    fn memory(name: &str, mtime: &str) -> Self {
        Self::of("memory-file", &format!("memory/{name}"), memory_file(name))
            .header("ME-Backfill-Mtime", mtime)
    }

    fn of(kind: &str, source: &str, body: Vec<u8>) -> Self {
        let headers = [
            ("ME-Harness", "claude-code"),
            ("ME-Backfill-Kind", kind),
            ("ME-Backfill-Mode", "dry-run"),
            ("ME-Backfill-Source", source),
            ("ME-Client-Version", "0.1.0"),
            ("ME-Project-Root", "/work/fixture/p"),
            ("ME-Project-Dev-Root", "/work/fixture"),
            ("ME-Project-Origin-Url", "https://example.com/example/p.git"),
        ];
        Self {
            headers: headers
                .iter()
                .map(|(n, v)| ((*n).to_owned(), (*v).to_owned()))
                .collect(),
            body: body.into(),
        }
    }

    fn header(mut self, name: &str, value: &str) -> Self {
        self.headers.retain(|(n, _)| !n.eq_ignore_ascii_case(name));
        self.headers.push((name.to_owned(), value.to_owned()));
        self
    }

    fn without(mut self, name: &str) -> Self {
        self.headers.retain(|(n, _)| !n.eq_ignore_ascii_case(name));
        self
    }

    fn repeated(mut self, name: &str) -> Self {
        let value = self
            .headers
            .iter()
            .find(|(n, _)| n == name)
            .unwrap()
            .1
            .clone();
        self.headers.push((name.to_owned(), value));
        self
    }

    fn body(mut self, body: impl Into<Vec<u8>>) -> Self {
        self.body = Bytes::from(body.into());
        self
    }

    /// The same upload as a write under `preview`.
    fn write(self, preview: &str) -> Self {
        self.header("ME-Backfill-Mode", "write")
            .header("ME-Backfill-Preview", preview)
    }
}

/// What the route answered: the status and the JSON body (`Null` when there is none).
async fn send(server: &TestServer, machine: &str, upload: &Upload) -> (u16, Value) {
    let mut request = server
        .client
        .post(format!("{}/backfill/uploads", server.url))
        .bearer_auth(token(machine))
        .body(upload.body.clone());
    for (name, value) in &upload.headers {
        request = request.header(name, value);
    }
    let response = request.send().await.unwrap();
    let status = response.status().as_u16();
    let text = response.text().await.unwrap();
    (status, serde_json::from_str(&text).unwrap_or(Value::Null))
}

/// A dry run of `upload`, then its write under the dry run's preview; both reports.
async fn dry_run_then_write(server: &TestServer, upload: &Upload) -> (Value, Value) {
    let (status, dry) = send(server, "laptop", upload).await;
    assert_eq!(status, 200, "{dry}");
    let preview = dry["preview"].as_str().unwrap().to_owned();
    let (status, write) = send(server, "laptop", &upload.clone().write(&preview)).await;
    assert_eq!(status, 200, "{write}");
    assert_eq!(write["committed"], true, "{write}");
    (dry, write)
}

/// The facts of a store, as what an importer decides of them.
async fn facts_of(engine: &memory_engine::MemoryEngine) -> Vec<String> {
    let mut facts: Vec<String> = engine
        .list_active_facts(None)
        .await
        .unwrap()
        .into_iter()
        .map(|f| {
            json!([
                f.content,
                f.fact_type,
                f.t_created,
                f.t_valid,
                f.base_importance,
                f.metadata["capture"],
                f.metadata["memory_type"],
            ])
            .to_string()
        })
        .collect();
    facts.sort();
    facts
}

/// One file gives one set of facts, whichever importer reads it (#1172): each transcript and memory
/// fixture, uploaded to a server and bootstrapped into an embedded store.
#[tokio::test]
async fn a_bootstrap_makes_the_facts_a_backfill_makes() {
    let logs = fixtures_dir().join("claude-code-transcripts/-work-fixture-p");
    let notes = fixtures_dir().join("claude-code-memory");
    let mut made = 0;
    for (kind, dir, extension) in [("transcript", logs, "jsonl"), ("memory-file", notes, "md")] {
        for entry in std::fs::read_dir(&dir).unwrap() {
            let path = entry.unwrap().path();
            if path.extension().is_none_or(|e| e != extension) {
                continue;
            }
            let name = path.file_name().unwrap().to_str().unwrap().to_owned();
            // Half a second past the date the upload states.
            let modified = Duration::from_millis(1_773_990_000_500);
            let stated = memory_engine::types::Timestamp::from_timestamp(1_773_990_000, 0).unwrap();

            let server = TestServer::start_with_denylist(&[]).await;
            let upload = Upload::of(kind, &name, std::fs::read(&path).unwrap())
                .header("ME-Backfill-Mtime", &stated.to_utc_seconds());
            dry_run_then_write(&server, &upload).await;
            let uploaded = facts_of(&server.engine).await;

            let alone = tempfile::tempdir().unwrap();
            let copy = alone.path().join(&name);
            std::fs::copy(&path, &copy).unwrap();
            let file = std::fs::File::options().write(true).open(&copy).unwrap();
            file.set_modified(std::time::UNIX_EPOCH + modified).unwrap();
            let engine = memory_engine::MemoryEngine::builder(4).build().unwrap();
            let config = memory_engine::BootstrapConfig {
                scope: Some("project:p".into()),
                ..Default::default()
            };
            match kind {
                "transcript" => engine.bootstrap_directory(alone.path(), &config).await,
                _ => {
                    engine
                        .bootstrap_memory_directory(alone.path(), &config)
                        .await
                }
            }
            .unwrap();
            assert_eq!(facts_of(&engine).await, uploaded, "{name}");
            made += uploaded.len();
        }
    }
    assert!(made > 8, "the fixtures make facts: {made}");
}

/// Open a connection, send `upload`'s headers with `Content-Length: claimed` and the first
/// `sent` bytes of its body, and return the stream, its body left half-sent.
async fn half_sent(
    server: &TestServer,
    upload: &Upload,
    claimed: u64,
    sent: &[u8],
) -> tokio::net::TcpStream {
    use std::fmt::Write as _;
    use tokio::io::AsyncWriteExt;
    let host = server.url.trim_start_matches("http://");
    let mut stream = tokio::net::TcpStream::connect(host).await.unwrap();
    let mut head = format!(
        "POST /backfill/uploads HTTP/1.1\r\nHost: {host}\r\nAuthorization: Bearer {}\r\nContent-Length: {claimed}\r\n",
        token("laptop")
    );
    for (name, value) in &upload.headers {
        write!(head, "{name}: {value}\r\n").unwrap();
    }
    head.push_str("\r\n");
    stream.write_all(head.as_bytes()).await.unwrap();
    stream.write_all(sent).await.unwrap();
    stream
}

/// The status the route answers from `upload`'s headers alone, its body claimed and never sent.
async fn status_from_headers(server: &TestServer, upload: &Upload, claimed: u64) -> u16 {
    use tokio::io::AsyncReadExt;
    let mut stream = half_sent(server, upload, claimed, b"").await;
    let mut answer = vec![0; 12];
    tokio::time::timeout(Duration::from_secs(10), stream.read_exact(&mut answer))
        .await
        .expect("an answer before any body byte")
        .unwrap();
    String::from_utf8(answer[9..12].to_vec())
        .unwrap()
        .parse()
        .unwrap()
}

/// The rows an upload can write.
fn rows(server: &TestServer) -> [i64; 5] {
    [
        "SELECT COUNT(*) FROM events",
        "SELECT COUNT(*) FROM facts",
        "SELECT COUNT(*) FROM lifecycle_receipts",
        "SELECT COUNT(*) FROM lifecycle_segments",
        "SELECT COUNT(*) FROM activities",
    ]
    .map(|sql| server.number(sql))
}

fn fixtures_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures")
}

/// Every file under `dir`, its subdirectories included, sorted.
fn files(dir: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    for entry in std::fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        if path.is_dir() {
            out.extend(files(&path));
        } else {
            out.push(path);
        }
    }
    out.sort();
    out
}

fn string_leaves<'a>(value: &'a Value, out: &mut Vec<&'a str>) {
    match value {
        Value::String(s) => out.push(s),
        Value::Array(items) => items.iter().for_each(|v| string_leaves(v, out)),
        Value::Object(map) => map.values().for_each(|v| string_leaves(v, out)),
        _ => {}
    }
}

fn holds_no_local_path(path: &Path, text: &str) {
    for local in ["/home/", "/Users/", "/tmp/", "/var/folders/"] {
        assert!(!text.contains(local), "{} holds {local}", path.display());
    }
}

/// The repository is public: no fixture holds a local path or a string a redaction rule would
/// change. Every transcript line but the one malformed on purpose is a JSON object.
#[test]
fn fixtures_are_public_safe() {
    let transcripts = files(&fixtures_dir().join("claude-code-transcripts"));
    let mut malformed = 0;
    let mut lines = 0;
    for path in transcripts
        .iter()
        .filter(|p| p.extension().is_some_and(|e| e == "jsonl"))
    {
        let text = std::fs::read_to_string(path).unwrap();
        holds_no_local_path(path, &text);
        for line in text.lines() {
            lines += 1;
            let Ok(json) = serde_json::from_str::<Value>(line) else {
                malformed += 1;
                continue;
            };
            assert!(json.is_object(), "{}: {line}", path.display());
            let mut leaves = Vec::new();
            string_leaves(&json, &mut leaves);
            for leaf in leaves {
                assert_eq!(
                    memory_engine::redact::scrub(leaf).unwrap(),
                    leaf,
                    "{}: a redaction rule matches a fixture string",
                    path.display()
                );
            }
        }
    }
    assert_eq!(malformed, 1, "exactly one line is malformed on purpose");
    assert!(lines > 40, "{lines} transcript lines");

    let memories = files(&fixtures_dir().join("claude-code-memory"));
    assert!(memories.len() >= 6, "{memories:?}");
    for path in &memories {
        let text = String::from_utf8(std::fs::read(path).unwrap()).unwrap();
        holds_no_local_path(path, &text);
        assert_eq!(
            memory_engine::redact::scrub(&text).unwrap(),
            text,
            "{}: a redaction rule matches the file",
            path.display()
        );
    }
    let readme = fixtures_dir().join("claude-code-transcripts/README.md");
    holds_no_local_path(&readme, &std::fs::read_to_string(&readme).unwrap());
}

/// Every check of decision 3, in its order, and nothing stored on any refusal.
#[tokio::test]
#[allow(clippy::too_many_lines)] // the route's whole check table, one step after the other
async fn the_upload_checks_run_in_order() {
    let server = TestServer::start_with_denylist(&[]).await;
    let ok = Upload::transcript();
    let error = |answer: &(u16, Value)| answer.1["error"].as_str().unwrap_or_default().to_owned();

    // 2: a required header missing, repeated, too long or off its grammar.
    for name in [
        "ME-Harness",
        "ME-Backfill-Kind",
        "ME-Backfill-Mode",
        "ME-Backfill-Source",
        "ME-Client-Version",
    ] {
        let missing = send(&server, "laptop", &ok.clone().without(name)).await;
        assert_eq!(
            (missing.0, error(&missing)),
            (400, name.to_owned()),
            "missing {name}"
        );
        let repeated = send(&server, "laptop", &ok.clone().repeated(name)).await;
        assert_eq!(
            (repeated.0, error(&repeated)),
            (400, name.to_owned()),
            "repeated {name}"
        );
        let long = send(
            &server,
            "laptop",
            &ok.clone().header(name, &"a".repeat(4097)),
        )
        .await;
        assert_eq!(long.0, 400, "a long {name}");
    }
    for (name, value) in [
        ("ME-Harness", "Claude-Code"),
        ("ME-Backfill-Kind", "trans_script"),
        ("ME-Backfill-Kind", &"a".repeat(33)),
        ("ME-Backfill-Mode", "commit"),
        ("ME-Backfill-Source", "/abs/path.jsonl"),
        ("ME-Backfill-Source", "a/../b.jsonl"),
        ("ME-Backfill-Source", "./b.jsonl"),
        ("ME-Backfill-Source", "a%0Ab.jsonl"),
        ("ME-Backfill-Source", "a%zz"),
        ("ME-Client-Version", "0 1"),
        ("ME-Backfill-Mtime", "2026-03-19 10:00:00"),
    ] {
        let answer = send(&server, "laptop", &ok.clone().header(name, value)).await;
        assert_eq!(
            (answer.0, error(&answer)),
            (400, name.to_owned()),
            "{name}: {value}"
        );
    }
    let memory = Upload::memory("user_role.md", "2026-03-20T08:00:00Z");
    let no_mtime = send(
        &server,
        "laptop",
        &memory.clone().without("ME-Backfill-Mtime"),
    )
    .await;
    assert_eq!(
        (no_mtime.0, error(&no_mtime)),
        (400, "ME-Backfill-Mtime".to_owned())
    );
    let no_preview = send(
        &server,
        "laptop",
        &ok.clone().header("ME-Backfill-Mode", "write"),
    )
    .await;
    assert_eq!(
        (no_preview.0, error(&no_preview)),
        (400, "ME-Backfill-Preview".to_owned())
    );
    for preview in ["A".repeat(64), "a".repeat(63), "g".repeat(64)] {
        let answer = send(&server, "laptop", &ok.clone().write(&preview)).await;
        assert_eq!(
            (answer.0, error(&answer)),
            (400, "ME-Backfill-Preview".to_owned())
        );
    }

    // 3: an unknown harness or kind, before any body byte; an envelope fault comes first.
    let codex = ok.clone().header("ME-Harness", "codex");
    assert_eq!(status_from_headers(&server, &codex, 10).await, 422);
    let kind = ok.clone().header("ME-Backfill-Kind", "no-such-kind");
    assert_eq!(status_from_headers(&server, &kind, 10).await, 422);
    let both = codex.clone().without("ME-Client-Version");
    assert_eq!(send(&server, "laptop", &both).await.0, 400);

    // 5: a declared size over the kind's limit, from the headers alone.
    let over = u64::try_from(memory_engine::BACKFILL_TRANSCRIPT_BYTES).unwrap() + 1;
    assert_eq!(status_from_headers(&server, &ok, over).await, 413);
    for kind in ["memory-file", "claude-mem", "claude-memory"] {
        let upload = memory.clone().header("ME-Backfill-Kind", kind);
        let over = u64::try_from(memory_engine::BACKFILL_BODY_BYTES).unwrap() + 1;
        assert_eq!(
            status_from_headers(&server, &upload, over).await,
            413,
            "{kind}"
        );
    }
    assert_eq!(
        status_from_headers(&server, &kind, over).await,
        422,
        "the kind first"
    );

    // 6: one upload at a time; the slot is taken before the body is read.
    let held = half_sent(&server, &ok, 1000, b"{").await;
    tokio::time::sleep(Duration::from_millis(100)).await;
    let busy = send(&server, "laptop", &ok).await;
    assert_eq!(busy.0, 503, "{}", busy.1);
    assert_eq!(
        status_from_headers(&server, &ok, over).await,
        413,
        "the size first"
    );
    drop(held);
    tokio::time::sleep(Duration::from_millis(100)).await;

    // 9: a body the reader cannot read at all.
    let unread = send(
        &server,
        "laptop",
        &ok.clone().body(b"[1]\nnot json\n".to_vec()),
    )
    .await;
    assert_eq!((unread.0, error(&unread)), (422, "no session".to_owned()));
    let latin = memory.clone().body(b"caf\xe9".to_vec());
    assert_eq!(send(&server, "laptop", &latin).await.0, 422);
    assert_eq!(rows(&server), [0; 5], "nothing stored on any refusal");
    let accepted = send(&server, "laptop", &ok).await;
    assert_eq!(accepted.0, 200, "{}", accepted.1);
    assert_eq!(rows(&server), [0; 5], "a dry run stores nothing");

    // 4: without a denylist every upload is refused, a dry run included, before its size.
    let refusing = TestServer::start().await;
    assert_eq!(status_from_headers(&refusing, &ok, over).await, 503);
    let refused = send(&refusing, "laptop", &ok).await;
    assert_eq!(refused.0, 503);
    assert!(error(&refused).contains(DENYLIST_VARIABLE), "{}", refused.1);
    assert_eq!(
        status_from_headers(&refusing, &kind, 10).await,
        422,
        "the kind first"
    );
}

/// A write commits only the effects its dry run showed: the dry run's preview commits, and any
/// change since (the body, a header, the denylist, the store) is a 412 that stores nothing.
#[tokio::test]
async fn a_write_needs_the_preview_of_its_dry_run() {
    let mut server = TestServer::start_with_denylist(&[]).await;
    let upload = Upload::transcript();
    let (_, dry) = send(&server, "laptop", &upload).await;
    let preview = dry["preview"].as_str().unwrap().to_owned();
    assert_eq!(preview.len(), 64);

    let changed_body = upload.clone().body(subagent()).write(&preview);
    let other_fact = upload
        .clone()
        .header("ME-Project-Origin-Url", "https://example.com/example/q.git")
        .write(&preview);
    // An edit no item reads, in a skipped `progress` entry, is still another body.
    let text = String::from_utf8(transcript()).unwrap();
    assert!(text.contains(r#""hookName":"Stop""#));
    let skipped_edit = upload
        .clone()
        .body(text.replacen(r#""hookName":"Stop""#, r#""hookName":"Edited""#, 1))
        .write(&preview);
    for stale in [changed_body, other_fact, skipped_edit] {
        let answer = send(&server, "laptop", &stale).await;
        assert_eq!(answer.0, 412, "{}", answer.1);
        assert_eq!(rows(&server), [0; 5]);
    }
    let memory = Upload::memory("user_role.md", "2026-03-20T08:00:00Z");
    let (_, memory_dry) = send(&server, "laptop", &memory).await;
    let memory_preview = memory_dry["preview"].as_str().unwrap();
    let recopied = memory
        .clone()
        .header("ME-Backfill-Mtime", "2026-03-21T08:00:00Z")
        .write(memory_preview);
    assert_eq!(send(&server, "laptop", &recopied).await.0, 412);

    server
        .restart_with_denylist(Some(vec!["verbose".to_owned()]))
        .await;
    let answer = send(&server, "laptop", &upload.clone().write(&preview)).await;
    assert_eq!(answer.0, 412, "another denylist since the dry run");
    server.restart_with_denylist(Some(Vec::new())).await;

    let live = fixture("user-prompt-submit")
        .header("ME-Event-Time", "2026-03-19T10:52:00Z")
        .json(|b| b["session_id"] = json!(SESSION));
    assert!(
        server
            .post_event("laptop", &live)
            .await
            .is(204, Some("stored"))
    );
    let answer = send(&server, "laptop", &upload.clone().write(&preview)).await;
    assert_eq!(answer.0, 412, "a capture of the session since the dry run");

    let (_, dry) = send(&server, "laptop", &upload).await;
    let fresh = dry["preview"].as_str().unwrap();
    let (status, write) = send(&server, "laptop", &upload.clone().write(fresh)).await;
    assert_eq!(status, 200, "{write}");
    assert_eq!(write["committed"], true);
    assert_eq!(write["preview"], dry["preview"]);
}

/// The report holds no byte the store would not: canaries in the source and in every content
/// field are redacted, and a machine token in a project fact appears nowhere.
#[tokio::test]
async fn the_report_never_echoes_an_unredacted_byte() {
    let server = TestServer::start_with_denylist(&["fixturehost"]).await;
    let aws = format!("AKIA{}", "IOSFODNN7EXAMPLE");
    let ghp = common::ghp();
    let token = common::machine_token();
    let secret = |what: &str| format!("{what} {aws} {ghp} on fixturehost");
    let entry = |uuid: &str, kind: &str, rest: &Value| {
        let mut entry = json!({
            "type": kind, "uuid": uuid, "timestamp": "2026-03-19T10:00:00.000Z",
            "sessionId": "s", "cwd": format!("/work/fixturehost/{aws}"), "version": "2.1.310",
        });
        entry
            .as_object_mut()
            .unwrap()
            .extend(rest.as_object().unwrap().clone());
        entry.to_string()
    };
    let lines = [
        entry(
            "u1",
            "user",
            &json!({ "message": { "content": secret("prompt") } }),
        ),
        entry(
            "u2",
            "assistant",
            &json!({ "message": { "id": "m1", "content": [
            { "type": "tool_use", "id": "t1", "name": "Bash", "input": { "command": secret("input") } },
        ], "stop_reason": "tool_use" } }),
        ),
        entry(
            "u3",
            "user",
            &json!({ "message": { "content": [
            { "type": "tool_result", "tool_use_id": "t1", "content": secret("result") },
        ] } }),
        ),
        entry(
            "u4",
            "assistant",
            &json!({ "message": { "id": "m2", "content": [
            { "type": "text", "text": secret("final") },
        ], "stop_reason": "end_turn" } }),
        ),
        entry(
            "u5",
            "user",
            &json!({ "isCompactSummary": true, "message": { "content": secret("summary") } }),
        ),
    ];
    let upload = Upload::transcript()
        .body(lines.join("\n").into_bytes())
        .header(
            "ME-Backfill-Source",
            &format!("projects/fixturehost/{aws}.jsonl"),
        )
        .header("ME-Project-Branch", &token);

    let (status, report) = send(&server, "laptop", &upload).await;

    assert_eq!(status, 200, "{report}");
    let text = report.to_string();
    for canary in [aws.as_str(), ghp.as_str(), token.as_str(), "fixturehost"] {
        assert!(!text.contains(canary), "the report echoes {canary}: {text}");
    }
    assert_eq!(report["project"]["dropped"]["branch"], "machine_token");
    assert_eq!(
        report["facts"]["items"].as_array().unwrap().len(),
        2,
        "{report}"
    );
    let (_, write) = dry_run_then_write(&server, &upload).await;
    let text = write.to_string();
    for canary in [aws.as_str(), ghp.as_str(), token.as_str(), "fixturehost"] {
        assert!(!text.contains(canary), "the write's report echoes {canary}");
    }
    for (_, bytes) in store_bytes(&server) {
        for canary in [&aws, &ghp, &token] {
            assert!(!holds(&bytes, canary.as_bytes()), "{canary} is on disk");
        }
    }
}

#[tokio::test]
async fn an_upload_records_no_lane() {
    for lane in ["infra-38", "%zz"] {
        let server = TestServer::start_with_denylist(&[]).await;
        let upload = Upload::transcript().header("ME-Lane", lane);
        let (dry, write) = dry_run_then_write(&server, &upload).await;
        for report in [&dry, &write] {
            assert!(report["project"]["facts"].get("lane").is_none(), "{report}");
            assert!(
                report["project"]["dropped"].get("lane").is_none(),
                "{report}"
            );
        }
        let events = imported_events(&server);
        assert_ne!(events, [] as [Value; 0]);
        for event in &events {
            assert!(event["project"]["facts"].get("lane").is_none(), "{event}");
            assert!(event["project"]["dropped"].get("lane").is_none(), "{event}");
        }
    }
}

/// The route redacts with the author denylist: every content member an upload stores loses the
/// literal, the provenance keeps it (machine-token rule only), and the report counts it.
#[tokio::test]
async fn an_upload_redacts_with_the_author_denylist() {
    let server = TestServer::start_with_denylist(&["verbose"]).await;

    let (dry, write) = dry_run_then_write(&server, &Upload::transcript()).await;

    assert_eq!(dry["denylist_literals"], 1);
    assert!(
        write["redaction"]["placeholders"]["denylist"]
            .as_u64()
            .unwrap()
            >= 5,
        "{write}"
    );
    let conn = rusqlite::Connection::open(server.db()).unwrap();
    let payloads: Vec<String> = conn
        .prepare("SELECT payload FROM events WHERE source = 'backfill'")
        .unwrap()
        .query_map([], |r| r.get(0))
        .unwrap()
        .map(Result::unwrap)
        .collect();
    assert!(payloads.len() > 15);
    for payload in &payloads {
        let payload: Value = serde_json::from_str(payload).unwrap();
        let mut content = payload.clone();
        content.as_object_mut().unwrap().remove("project");
        assert!(!content.to_string().contains("verbose"), "{content}");
        assert_eq!(payload["project"]["facts"]["root"], "/work/fixture/p");
    }
    let facts: Vec<String> = conn
        .prepare("SELECT content FROM facts")
        .unwrap()
        .query_map([], |r| r.get(0))
        .unwrap()
        .map(Result::unwrap)
        .collect();
    assert!(
        facts.iter().any(|f| f.contains("[REDACTED:denylist]")),
        "{facts:?}"
    );
    assert!(facts.iter().all(|f| !f.contains("verbose")));
}

// ── The acceptance (#1026) ───────────────────────────────────────────────────

/// The project facts of the upload's manifest row, as a session of that project sends them.
fn project_session() -> Vec<(&'static str, Vec<u8>)> {
    vec![
        ("ME-Project-Root", b"/work/fixture/p".to_vec()),
        ("ME-Project-Dev-Root", b"/work/fixture".to_vec()),
        (
            "ME-Project-Origin-Url",
            b"https://example.com/example/p.git".to_vec(),
        ),
    ]
}

fn other_project() -> Vec<(&'static str, Vec<u8>)> {
    vec![(
        "ME-Project-Origin-Url",
        b"https://example.com/example/q.git".to_vec(),
    )]
}

/// What `recall` of `query` finds for a session with `facts`: each result's content and kind.
async fn recall(
    server: &TestServer,
    facts: &[(&'static str, Vec<u8>)],
    query: &str,
) -> Vec<(i64, String, String)> {
    let borrowed: Vec<(&str, &[u8])> = facts.iter().map(|(n, v)| (*n, v.as_slice())).collect();
    let reply = server
        .tool_with("laptop", &borrowed, "recall", json!({ "query": query }))
        .await;
    assert!(!reply.is_error, "{reply:?}");
    let mut found: Vec<(i64, String, String)> = reply.json()["results"]
        .as_array()
        .unwrap()
        .iter()
        .map(|r| {
            (
                r["id"].as_i64().unwrap(),
                r["content"].as_str().unwrap().to_owned(),
                r["kind"].as_str().unwrap().to_owned(),
            )
        })
        .collect();
    found.sort();
    found
}

/// The imported events' payloads, in order-key order.
fn imported_events(server: &TestServer) -> Vec<Value> {
    let conn = rusqlite::Connection::open(server.db()).unwrap();
    let payloads: Vec<String> = conn
        .prepare(
            "SELECT payload FROM events WHERE source = 'backfill' ORDER BY timestamp,
                    CAST(json_extract(payload, '$.seq') AS INTEGER),
                    json_extract(payload, '$.event_id')",
        )
        .unwrap()
        .query_map([], |r| r.get(0))
        .unwrap()
        .map(Result::unwrap)
        .collect();
    payloads
        .iter()
        .map(|p| serde_json::from_str(p).unwrap())
        .collect()
}

/// Every table's row count, and the facts' summed access counts.
fn table_counts(server: &TestServer) -> Vec<(String, i64)> {
    let conn = rusqlite::Connection::open(server.db()).unwrap();
    let names: Vec<String> = conn
        .prepare("SELECT name FROM sqlite_master WHERE type = 'table' ORDER BY name")
        .unwrap()
        .query_map([], |r| r.get(0))
        .unwrap()
        .map(Result::unwrap)
        .collect();
    let mut counts: Vec<(String, i64)> = names
        .into_iter()
        .map(|name| {
            let n = conn
                .query_row(&format!("SELECT COUNT(*) FROM \"{name}\""), [], |r| {
                    r.get(0)
                })
                .unwrap();
            (name, n)
        })
        .collect();
    counts.push((
        "access_count".into(),
        server.number("SELECT COALESCE(SUM(access_count), 0) FROM facts"),
    ));
    counts
}

/// One transcript line of session `s`, at `time`, with `rest`.
fn entry(uuid: &str, kind: &str, time: &str, cwd: &str, rest: &Value) -> String {
    let mut entry = json!({
        "type": kind, "uuid": uuid, "timestamp": time, "sessionId": "s",
        "cwd": cwd, "version": "2.1.310",
    });
    entry
        .as_object_mut()
        .unwrap()
        .extend(rest.as_object().unwrap().clone());
    entry.to_string()
}

/// A transcript of one turn: a prompt, a tool call and its result, a final message, a summary.
fn one_turn(prefix: &str, cwd: &str, text: &dyn Fn(&str) -> String) -> Vec<u8> {
    let at = |s: u32| format!("2026-03-19T10:00:0{s}.000Z");
    let lines = [
        entry(
            &format!("{prefix}1"),
            "user",
            &at(0),
            cwd,
            &json!({ "message": { "content": text("prompt") } }),
        ),
        entry(
            &format!("{prefix}2"),
            "assistant",
            &at(1),
            cwd,
            &json!({ "message": { "id": format!("{prefix}m1"), "content": [
            { "type": "tool_use", "id": format!("{prefix}t"), "name": "Bash", "input": { "command": text("input") } },
        ], "stop_reason": "tool_use" } }),
        ),
        entry(
            &format!("{prefix}3"),
            "user",
            &at(2),
            cwd,
            &json!({ "message": { "content": [
            { "type": "tool_result", "tool_use_id": format!("{prefix}t"), "content": text("result") },
        ] } }),
        ),
        entry(
            &format!("{prefix}4"),
            "assistant",
            &at(3),
            cwd,
            &json!({ "message": { "id": format!("{prefix}m2"), "content": [
            { "type": "text", "text": text("final") },
        ], "stop_reason": "end_turn" } }),
        ),
        entry(
            &format!("{prefix}5"),
            "user",
            &at(4),
            cwd,
            &json!({ "isCompactSummary": true, "message": { "content": text("summary") } }),
        ),
    ];
    let mut body = lines.join("\n");
    body.push('\n');
    body.into_bytes()
}

/// A transcript larger than every other kind may be is imported to its last line: two turns with
/// more than 256 MiB of blank lines between them give what the two turns alone give (#1190).
#[tokio::test]
async fn a_transcript_over_256_mib_is_read_to_its_end() {
    let turn = |p: &str| one_turn(p, "/work/fixture/p", &|what| format!("{p} {what}"));
    let mut blank = vec![b' '; 1 << 20];
    *blank.last_mut().unwrap() = b'\n';
    // What the store holds, but for the times of receipt.
    let stored = |server: &TestServer| -> Vec<String> {
        let conn = rusqlite::Connection::open(server.db()).unwrap();
        [
            "SELECT json_group_array(json_array(id, content, fact_type, t_created, metadata,
                    source_event_id, scope_id, importance)) FROM facts",
            "SELECT json_group_array(json_array(id, session_id, number, start_key, last_key, counts,
                    main_turns, final_key, final_fact, ended_by)) FROM lifecycle_segments",
            "SELECT json_group_array(json_array(machine, event_id, hex(body_sha256), event_row))
               FROM lifecycle_receipts",
            "SELECT json_group_array(json_array(id, tool_name, args_hash, occurrence_count,
                    last_seen)) FROM activities",
        ]
        .map(|sql| conn.query_row(sql, [], |r| r.get(0)).unwrap())
        .into()
    };
    let mut answers = Vec::new();
    for blanks in [0, 257] {
        let mut body = turn("a");
        for _ in 0..blanks {
            body.extend_from_slice(&blank);
        }
        body.extend(turn("b"));
        let size = body.len();
        let server = TestServer::start_with_denylist(&[]).await;
        let (_, write) = dry_run_then_write(&server, &Upload::transcript().body(body)).await;
        assert_eq!(write["body"]["bytes"], size);
        assert_eq!(write["events"]["stored"], 8, "{write}");
        let stored = stored(&server);
        assert!(stored[0].contains("b final"), "{}", stored[0]);
        answers.push((write["facts"].clone(), imported_events(&server), stored));
    }
    assert_eq!(answers[0], answers[1]);
}

/// An uploaded transcript is imported as if captured live: every event in the log, in order,
/// with its outcome, tool I/O cut to 512 bytes, and the final messages and the summary
/// recalled in their project, never in another.
#[tokio::test]
async fn a_transcript_imports_as_if_captured_live() {
    let server = TestServer::start_with_denylist(&[]).await;

    let (_, write) = dry_run_then_write(&server, &Upload::transcript()).await;

    let events = imported_events(&server);
    let seen: Vec<String> = events
        .iter()
        .map(|p| {
            let outcome = p["outcome"]
                .as_str()
                .map(|o| format!(" {o}"))
                .unwrap_or_default();
            let tool = p["tool"]
                .as_str()
                .map(|t| format!(" {t}"))
                .unwrap_or_default();
            format!("{}{tool}{outcome}", p["kind"].as_str().unwrap())
        })
        .collect();
    assert_eq!(
        seen,
        [
            "prompt",
            "tool_use Bash success",
            "tool_use Read failure",
            "tool_use Read success",
            "tool_use mcp__me__recall success",
            "stop completed",
            "prompt",
            "tool_use Bash interrupted",
            "prompt",
            "tool_use Grep success",
            "prompt",
            "stop api_error",
            "prompt",
            "stop completed",
            "compact",
            "prompt",
            "stop completed",
            "prompt",
            "tool_use Task success",
            "stop completed",
            "prompt",
        ]
    );
    assert_eq!(write["events"]["stored"], 21, "{write}");
    assert_eq!(write["events"]["duplicate"], 1, "the forked entry");
    assert_eq!(write["events"]["pending"], 1);
    assert_eq!(write["census"]["incomplete_turn"], 4);
    for payload in events.iter().filter(|p| p["kind"] == "tool_use") {
        assert!(payload["input"].to_string().len() <= 512 + 2, "{payload}");
        assert!(payload["result"].as_str().is_none_or(|r| r.len() <= 512));
        assert_eq!(
            payload["source"],
            Value::Null,
            "the payload is live capture's"
        );
        assert_eq!(payload["machine"], "laptop");
    }
    // Once embedded (the mock gives every text one vector), recall finds every memory of the
    // project, and none from another project or a keyless session.
    server.wait_drained().await;
    let mut kinds: Vec<String> = recall(&server, &project_session(), "flag")
        .await
        .into_iter()
        .map(|(_, _, kind)| kind)
        .collect();
    kinds.sort();
    assert_eq!(
        kinds,
        [
            "compaction summary",
            "final message",
            "final message",
            "final message",
            "final message"
        ]
    );
    assert_eq!(recall(&server, &other_project(), "flag").await.len(), 0);
    assert!(
        recall(&server, &[], "flag").await.is_empty(),
        "a keyless session"
    );
}

/// Facts are filed under the key the upload's project facts derive: the remote's, else the path
/// key `<machine>:<path>` below the dev root, else the machine's bucket.
#[tokio::test]
async fn facts_are_filed_under_the_uploads_key() {
    let server = TestServer::start_with_denylist(&[]).await;
    let memory = || Upload::memory("feedback_tests_first.md", "2026-03-20T08:00:00Z");
    let cases = [
        (memory(), "user:alice/project:example.com%2Fexample%2Fp"),
        (
            memory().without("ME-Project-Origin-Url"),
            "user:alice/project:laptop%3Ap",
        ),
        (
            memory()
                .without("ME-Project-Origin-Url")
                .without("ME-Project-Root")
                .without("ME-Project-Dev-Root"),
            "unscoped:laptop",
        ),
    ];
    for (upload, home) in cases {
        let (_, write) = dry_run_then_write(&server, &upload).await;
        assert_eq!(write["project"]["home"], home, "{write}");
        assert_eq!(write["facts"]["items"][0]["home"], home);
        let scope = server.engine.resolve_scope_path(home).unwrap();
        let filed = server.number(&format!(
            "SELECT COUNT(*) FROM facts WHERE scope_id = {scope}"
        ));
        assert_eq!(filed, 1, "{home}");
    }
}

/// Redaction applies to every text an upload stores: placeholders stored and counted, and no
/// canary, nor the denylist literal, in the store's files or in the report.
#[tokio::test]
async fn redaction_applies_to_every_imported_text() {
    let server = TestServer::start_with_denylist(&["fixturehost"]).await;
    let aws = format!("AKIA{}", "IOSFODNN7EXAMPLE");
    let ghp = common::ghp();
    let text = |what: &str| format!("{what} {aws} {ghp} on fixturehost");
    let body = one_turn("r", &format!("/work/fixturehost/{aws}"), &text);
    let transcript = Upload::transcript().body(body);
    let memory = Upload::memory("user_role.md", "2026-03-20T08:00:00Z").body(format!(
        "---\nname: x\nmetadata:\n  type: user\n---\n{}\n",
        text("memory")
    ));

    let mut reports = Vec::new();
    for upload in [transcript, memory] {
        let (dry, write) = dry_run_then_write(&server, &upload).await;
        reports.push(dry);
        reports.push(write);
    }

    let placeholders = &reports[1]["redaction"]["placeholders"];
    for rule in ["aws-access-key", "github-pat", "denylist"] {
        assert!(
            placeholders[rule].as_u64().unwrap() >= 5,
            "{rule}: {placeholders}"
        );
    }
    assert!(reports[1]["redaction"]["found"].as_u64().unwrap() >= 15);
    let events = imported_events(&server);
    assert_eq!(
        events[0]["prompt"],
        "prompt [REDACTED:aws-access-key] [REDACTED:github-pat] on [REDACTED:denylist]"
    );
    assert_eq!(
        events[0]["cwd"],
        "/work/[REDACTED:denylist]/[REDACTED:aws-access-key]"
    );
    for canary in [aws.as_str(), ghp.as_str(), "fixturehost"] {
        for report in &reports {
            assert!(
                !report.to_string().contains(canary),
                "the report holds {canary}"
            );
        }
        for (name, bytes) in store_bytes(&server) {
            assert!(!holds(&bytes, canary.as_bytes()), "{name} holds {canary}");
        }
    }
}

/// A call that touches a sensitive path is a stub: its tool, path, outcome and time, and
/// nothing of its input or result.
#[tokio::test]
async fn a_sensitive_path_call_is_a_stub() {
    let server = TestServer::start_with_denylist(&[]).await;

    let (dry, write) = dry_run_then_write(&server, &Upload::transcript()).await;

    let stub = imported_events(&server)
        .into_iter()
        .find(|p| p["input"]["sensitive_path"].is_string())
        .expect("a stub");
    assert_eq!(stub["tool"], "Read");
    assert_eq!(
        stub["input"],
        json!({ "sensitive_path": "/work/fixture/p/.env" })
    );
    assert_eq!(stub["result"], Value::Null);
    assert_eq!(stub["outcome"], "success");
    assert_eq!(
        dry["stubs"],
        json!([{ "tool": "Read", "path": "/work/fixture/p/.env", "time": "2026-03-19T10:00:05Z" }])
    );
    assert_eq!(write["redaction"]["stubbed"], 1);
    for (name, bytes) in store_bytes(&server) {
        assert!(
            !holds(&bytes, b"FIXTURE_MODE"),
            "{name} holds the file's content"
        );
    }
}

/// A denylist literal inside the stub's own key name rewrites neither the stored stub nor the
/// report's list of stubs: the key is the core's, only its value loses the literal.
#[tokio::test]
async fn a_stub_is_reported_whatever_the_denylist_holds() {
    let server = TestServer::start_with_denylist(&["path", "fixture"]).await;

    let (dry, write) = dry_run_then_write(&server, &Upload::transcript()).await;

    let path = format!("/work/[REDACTED:denylist]/p/{}", ".env");
    let want = json!([{ "tool": "Read", "path": path, "time": "2026-03-19T10:00:05Z" }]);
    assert_eq!(dry["stubs"], want, "{dry}");
    assert_eq!(write["stubs"], want);
    let stub = imported_events(&server)
        .into_iter()
        .find(|p| p["tool"] == "Read" && p["result"].is_null())
        .expect("the stub");
    assert_eq!(stub["input"], json!({ "sensitive_path": path }));
}

/// #1187: Claude Code records a subagent's entry in its own file and, under another `agentId`, in the
/// main transcript. Whichever is uploaded first, the other's copy is a duplicate; the same entry
/// with another text still collides.
#[tokio::test]
async fn a_subagents_entry_recorded_in_two_files_is_a_duplicate() {
    let copy = |agent: &str, usage: u32, stop: Value, result: &str| {
        let side = |uuid: &str, kind: &str, s: u32, message: Value| {
            entry(
                uuid,
                kind,
                &format!("2026-03-19T10:00:0{s}.000Z"),
                "/work/fixture/p",
                &json!({ "isSidechain": true, "agentId": agent, "message": message }),
            )
        };
        let lines = [
            side("p1", "user", 0, json!({ "content": "look into it" })),
            side(
                "a1",
                "assistant",
                1,
                json!({
                    "id": "m1", "usage": { "output_tokens": usage }, "stop_reason": stop,
                    "content": [{
                        "type": "tool_use", "id": "t1", "name": "Bash", "input": { "command": "ls" },
                    }],
                }),
            ),
            side(
                "r1",
                "user",
                2,
                json!({ "content": [{
                    "type": "tool_result", "tool_use_id": "t1", "content": result,
                }] }),
            ),
        ];
        Upload::transcript().body((lines.join("\n") + "\n").into_bytes())
    };
    let main = copy("a-main", 1, Value::Null, "two files");
    let own = copy("a-own", 7, json!("tool_use"), "two files");
    for (first, second) in [(&main, &own), (&own, &main)] {
        let server = TestServer::start_with_denylist(&[]).await;
        let (dry, _) = dry_run_then_write(&server, first).await;
        assert_eq!(dry["events"]["stored"], 2, "the prompt and the call: {dry}");
        let before = imported_events(&server);

        let (dry, write) = dry_run_then_write(&server, second).await;
        assert_eq!(dry["events"]["collision"], 0, "{dry}");
        assert_eq!(write["events"]["duplicate"], 2, "{write}");
        assert_eq!(imported_events(&server), before, "the first copy stays");

        let edited = copy("a-own", 7, json!("tool_use"), "three files");
        let (_, dry) = send(&server, "laptop", &edited).await;
        assert_eq!(dry["events"]["collision"], 1, "{dry}");
        assert_eq!(dry["events"]["duplicate"], 1, "{dry}");
    }
}

/// A fork's file repeats the original's assistant message under its own session: once the
/// original is imported, the fork's copy is a duplicate of it, never a collision.
#[tokio::test]
async fn a_forks_repeated_message_is_a_duplicate_of_the_original() {
    let server = TestServer::start_with_denylist(&[]).await;
    let at = |s: u32| format!("2026-03-19T10:00:0{s}.000Z");
    let message = |uuid: &str, s: u32, text: &str, stop: Value| {
        entry(
            uuid,
            "assistant",
            &at(s),
            "/work/fixture/p",
            &json!({ "message": {
            "id": "m1", "content": [{ "type": "text", "text": text }], "stop_reason": stop,
        } }),
        )
    };
    let original = [
        entry(
            "u1",
            "user",
            &at(0),
            "/work/fixture/p",
            &json!({ "message": { "content": "a prompt" } }),
        ),
        message("a1", 1, "part one", Value::Null),
        message("a2", 2, "part two", json!("end_turn")),
    ];
    let fork: Vec<String> = original
        .iter()
        .map(|line| {
            let mut value: Value = serde_json::from_str(line).unwrap();
            value["sessionId"] = json!("a-fork");
            value.to_string()
        })
        .collect();
    let file = |lines: &[String]| {
        let mut text = lines.join("\n");
        text.push('\n');
        Upload::transcript().body(text.into_bytes())
    };
    dry_run_then_write(&server, &file(&original)).await;

    let both: Vec<String> = original.iter().cloned().chain(fork).collect();
    let (dry, write) = dry_run_then_write(&server, &file(&both)).await;

    assert_eq!(dry["events"]["collision"], 0, "{dry}");
    assert_eq!(dry["events"]["stored"], 0);
    assert_eq!(
        write["events"]["duplicate"], 4,
        "the prompt and the stop, twice"
    );
    let stops: Vec<Value> = imported_events(&server)
        .into_iter()
        .filter(|p| p["kind"] == "stop")
        .collect();
    assert_eq!(stops.len(), 1);
    assert_eq!(stops[0]["message"], "part one\npart two");
}

/// A resumed session's file replays a block of its entries (#1173): each is imported once, at
/// its first occurrence, so the file writes, uploads again as duplicates, and a copy taken before
/// the resume meets the grown file with no collision.
#[tokio::test]
async fn a_resumed_sessions_replay_is_imported_once() {
    let server = TestServer::start_with_denylist(&[]).await;
    let (dry, write) = dry_run_then_write(&server, &Upload::resumed()).await;
    assert_eq!(dry["events"]["collision"], 0, "{dry}");
    assert_eq!(dry["census"]["skipped"]["replayed entry"], 5, "{dry}");
    assert_eq!(write["events"]["stored"], 5, "{write}");
    let events = imported_events(&server);
    let tool = events.iter().find(|p| p["kind"] == "tool_use").unwrap();
    assert!(
        tool["result"]
            .as_str()
            .is_some_and(|r| r.contains("3 passed")),
        "the original's output: {tool}"
    );
    assert!(
        events.iter().any(|p| p["kind"] == "stop"
            && p["message"] == "The three tests pass.\nNothing else changed."),
        "the stop at its original entry, its text once"
    );

    let (again, _) = dry_run_then_write(&server, &Upload::resumed()).await;
    assert_eq!(again["events"]["collision"], 0, "{again}");
    assert_eq!(again["events"]["stored"], 0, "{again}");
    assert_eq!(again["events"]["duplicate"], 5, "{again}");

    let fresh = TestServer::start_with_denylist(&[]).await;
    let file = resumed();
    let text = std::str::from_utf8(&file).unwrap();
    let mut before: String = text.lines().take(5).collect::<Vec<_>>().join("\n");
    before.push('\n');
    dry_run_then_write(&fresh, &Upload::resumed().body(before)).await;
    let (grown, _) = dry_run_then_write(&fresh, &Upload::resumed()).await;
    assert_eq!(grown["events"]["collision"], 0, "{grown}");
    assert_eq!(grown["events"]["duplicate"], 3, "{grown}");
    assert_eq!(grown["events"]["stored"], 2, "{grown}");
}

/// With the embedder down an upload stores and queues its memories: full-text recall finds them
/// at once, and the drain gives them their vectors once the embedder is up.
#[tokio::test]
async fn an_upload_with_the_embedder_down_stores_and_queues() {
    let mut server = TestServer::start_unreachable_with_denylist(&[]).await;

    let (_, write) = dry_run_then_write(&server, &Upload::transcript()).await;

    assert_eq!(write["facts"]["created"], 5, "{write}");
    assert_eq!(server.number("SELECT COUNT(*) FROM embed_queue"), 5);
    let found = recall(&server, &project_session(), "flag").await;
    assert_eq!(
        found.len(),
        3,
        "full-text recall, the embedder down: {found:?}"
    );
    server.bring_embedder_up().await;
    server.wait_drained().await;
    for (id, _, _) in found {
        assert!(server.has_vector(id).await, "fact {id}");
    }
}

/// The same file again, of either kind, adds no row and reinforces nothing.
#[tokio::test]
async fn re_uploading_the_same_file_adds_no_rows() {
    let server = TestServer::start_with_denylist(&[]).await;
    let uploads = [
        Upload::transcript(),
        Upload::memory("feedback_tests_first.md", "2026-03-20T08:00:00Z"),
    ];
    for upload in &uploads {
        dry_run_then_write(&server, upload).await;
    }
    server.wait_drained().await;
    let before = table_counts(&server);

    for upload in &uploads {
        let (dry, write) = dry_run_then_write(&server, upload).await;
        assert_eq!(dry["events"]["stored"], 0, "{dry}");
        assert_eq!(write["facts"]["items"], json!([]));
    }

    assert_eq!(table_counts(&server), before);
}

/// A forgotten fact stays absent: neither the same file again nor another file holding the same
/// text brings it back.
#[tokio::test]
async fn a_forgotten_fact_stays_absent_after_its_source_is_re_uploaded() {
    let server = TestServer::start_with_denylist(&[]).await;
    dry_run_then_write(&server, &Upload::transcript()).await;
    let text = "A terminal showing the new --verbose flag.";
    let (id, _, _) = recall(&server, &project_session(), "terminal")
        .await
        .into_iter()
        .find(|(_, content, _)| content == text)
        .expect("the final message is recalled");
    let facts = project_session();
    let borrowed: Vec<(&str, &[u8])> = facts.iter().map(|(n, v)| (*n, v.as_slice())).collect();
    let reply = server
        .tool_with(
            "laptop",
            &borrowed,
            "forget",
            json!({ "id": id, "reason": "wrong" }),
        )
        .await;
    assert!(!reply.is_error, "{reply:?}");

    let (again, _) = dry_run_then_write(&server, &Upload::transcript()).await;
    assert_eq!(
        again["facts"]["items"],
        json!([]),
        "the same file: all duplicates"
    );
    let copy = one_turn("f", "/work/fixture/p", &|what| {
        if what == "final" {
            text.to_owned()
        } else {
            format!("a {what}")
        }
    });
    let (other, _) = dry_run_then_write(&server, &Upload::transcript().body(copy)).await;
    let outcomes: Vec<(&str, &str)> = other["facts"]["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|f| {
            (
                f["capture"].as_str().unwrap(),
                f["outcome"].as_str().unwrap(),
            )
        })
        .collect();
    assert_eq!(
        outcomes,
        [
            ("final_message", "blocked"),
            ("compaction_summary", "created")
        ]
    );
    assert!(
        recall(&server, &project_session(), "terminal")
            .await
            .iter()
            .all(|(_, content, _)| content != text)
    );
}

/// A copy of a session that grew since the last upload adds only its new entries.
#[tokio::test]
async fn a_grown_transcript_adds_only_its_new_entries() {
    let server = TestServer::start_with_denylist(&[]).await;
    let file = transcript();
    let text = std::str::from_utf8(&file).unwrap();
    let mut head: String = text.lines().take(30).collect::<Vec<_>>().join("\n");
    head.push('\n');

    let (_, first) = dry_run_then_write(&server, &Upload::transcript().body(head)).await;
    let (grown, _) = dry_run_then_write(&server, &Upload::transcript()).await;

    let stored = first["events"]["stored"].as_u64().unwrap();
    assert_eq!(
        grown["events"]["duplicate"].as_u64().unwrap(),
        stored + 1,
        "and the fork"
    );
    assert_eq!(
        stored + grown["events"]["stored"].as_u64().unwrap(),
        21,
        "every event once"
    );
    assert_eq!(imported_events(&server).len(), 21);
}

/// A session the plugin captured live imports only what came before its first live event.
#[tokio::test]
async fn a_session_captured_live_imports_only_what_came_before() {
    let server = TestServer::start_with_denylist(&[]).await;
    for (name, time) in [
        ("user-prompt-submit", "2026-03-19T10:51:00Z"),
        ("stop", "2026-03-19T10:51:03Z"),
    ] {
        let live = fixture(name)
            .header("ME-Event-Time", time)
            .header("ME-Event-Seq", "000001")
            .json(|b| b["session_id"] = json!(SESSION));
        assert!(
            server
                .post_event("laptop", &live)
                .await
                .is(204, Some("stored"))
        );
    }

    let (dry, _) = dry_run_then_write(&server, &Upload::transcript()).await;

    let session = dry["sessions"]
        .as_array()
        .unwrap()
        .iter()
        .find(|s| s["id"] == SESSION)
        .unwrap()
        .clone();
    assert_eq!(session["live_since"], "2026-03-19T10:51:00Z");
    assert_eq!(dry["events"]["live_overlap"], 8, "{dry}");
    let times: Vec<String> = imported_events(&server)
        .iter()
        .map(|p| p["time"].as_str().unwrap().to_owned())
        .collect();
    assert_eq!(times.len(), 13);
    assert!(
        times.iter().all(|t| t.as_str() <= "2026-03-19T10:51:00Z"),
        "{times:?}"
    );
}

/// A parent and its subagent file store the same events, order keys and memories whichever is
/// uploaded first.
#[tokio::test]
async fn a_parent_and_its_subagent_file_store_the_same_in_either_order() {
    let parent = Upload::transcript();
    let child = Upload::transcript().header(
        "ME-Backfill-Source",
        &format!("projects/-work-fixture-p/{SESSION}/subagents/agent-a3c91f2.jsonl"),
    );
    let child = child.body(subagent());
    let mut stored = Vec::new();
    for order in [[&parent, &child], [&child, &parent]] {
        let server = TestServer::start_with_denylist(&[]).await;
        for upload in order {
            dry_run_then_write(&server, upload).await;
        }
        let mut events: Vec<(String, String, u64, String, String)> = imported_events(&server)
            .iter()
            .map(|p| {
                (
                    p["event_id"].as_str().unwrap().to_owned(),
                    p["time"].as_str().unwrap().to_owned(),
                    p["seq"].as_u64().unwrap(),
                    p["kind"].as_str().unwrap().to_owned(),
                    p["actor"].as_str().unwrap().to_owned(),
                )
            })
            .collect();
        events.sort();
        let conn = rusqlite::Connection::open(server.db()).unwrap();
        let mut facts: Vec<(String, String)> = conn
            .prepare("SELECT content, t_created FROM facts")
            .unwrap()
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
            .unwrap()
            .map(Result::unwrap)
            .collect();
        facts.sort();
        stored.push((events, facts));
    }
    assert_eq!(stored[0].0.len(), 21 + 3);
    assert_eq!(stored[0], stored[1]);
}

/// An activity log of a hook is no memory (#1383): written after its dry run, it leaves nothing.
#[tokio::test]
async fn an_activity_log_leaves_nothing() {
    let server = TestServer::start_with_denylist(&[]).await;
    let log = b"# activity\n\n- [2026-03-19 10:00 UTC] (5c0b84dc) Created a.md in b\n";
    let log = Upload::of("memory-file", "memory/activity.md", log.to_vec())
        .header("ME-Backfill-Mtime", "2026-03-20T08:00:00Z");
    let before = table_counts(&server);
    let (_, write) = dry_run_then_write(&server, &log).await;
    assert_eq!(write["census"]["skipped"]["log"], 1, "{write}");
    assert_eq!(table_counts(&server), before);
}

/// A native auto-memory file in the `my-dotfiles#134` format imports correctly: its type, its
/// Home, its metadata, its date by priority, found by `recall`; the index is skipped and a
/// `user` memory carries the `set_level` hint.
#[tokio::test]
async fn a_native_auto_memory_file_imports_correctly() {
    let server = TestServer::start_with_denylist(&[]).await;
    let mtime = "2026-03-20T08:00:00Z";
    let home = "user:alice/project:example.com%2Fexample%2Fp";
    let cases = [
        (
            "user_role.md",
            "Semantic",
            mtime,
            "created",
            Some("set_level"),
        ),
        (
            "feedback_tests_first.md",
            "Procedural",
            mtime,
            "created",
            None,
        ),
        (
            "feedback_red_before_green.md",
            "Procedural",
            mtime,
            "reinforced",
            None,
        ),
        (
            "project_release_2026_03_14.md",
            "Episodic",
            "2026-03-14T00:00:00Z",
            "created",
            None,
        ),
        (
            "reference_fixture_docs.md",
            "Semantic",
            "2026-02-01T09:00:00Z",
            "created",
            None,
        ),
    ];
    for (name, fact_type, date, outcome, hint) in cases {
        let (_, write) = dry_run_then_write(&server, &Upload::memory(name, mtime)).await;
        let item = &write["facts"]["items"][0];
        assert_eq!(
            item["fact_type"],
            fact_type.to_lowercase(),
            "{name}: {write}"
        );
        assert_eq!(item["t_created"], date, "{name}");
        assert_eq!(item["outcome"], outcome, "{name}");
        assert_eq!(item["hint"], json!(hint), "{name}");
        assert_eq!(item["home"], home, "{name}");
    }
    server.wait_drained().await;
    for name in ["MEMORY.md", "project_empty_stub.md"] {
        let before = table_counts(&server);
        let (status, report) = send(&server, "laptop", &Upload::memory(name, mtime)).await;
        assert_eq!(status, 200, "{report}");
        let reason = if name == "MEMORY.md" {
            "index"
        } else {
            "empty"
        };
        assert_eq!(report["census"]["skipped"][reason], 1, "{report}");
        assert_eq!(table_counts(&server), before);
    }
    let conn = rusqlite::Connection::open(server.db()).unwrap();
    let metadata: String = conn
        .query_row(
            "SELECT metadata FROM facts WHERE content LIKE 'The fixture CLI documents%'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    let metadata: Value = serde_json::from_str(&metadata).unwrap();
    assert_eq!(
        metadata,
        json!({
            "source": "memory-dir", "file": "reference_fixture_docs.md", "name": "fixture-docs",
            "description": "Where the fixture docs live", "memory_type": "reference",
            "route": "knowledge-base", "machine": "laptop",
        })
    );
    let found = recall(&server, &project_session(), "documents").await;
    assert!(
        found.iter().any(|(_, content, kind)| content
            == "The fixture CLI documents its flags in docs/flags.md."
            && kind == "remembered"),
        "{found:?}"
    );
    assert_eq!(
        recall(&server, &other_project(), "documents").await.len(),
        0
    );
}

fn post_to(server: &ServerProcess, machine: &str, upload: &Upload) -> reqwest::blocking::Response {
    let mut request = reqwest::blocking::Client::new()
        .post(format!("{}/backfill/uploads", server.url()))
        .bearer_auth(token(machine))
        .body(upload.body.clone());
    for (name, value) in &upload.headers {
        request = request.header(name, value);
    }
    request.send().unwrap()
}

/// The dry run and the write of `upload` against a server process; the write's report.
fn write_to(server: &ServerProcess, machine: &str, upload: &Upload) -> Value {
    let mut answers = Vec::new();
    let mut upload = upload.clone();
    for _ in 0..2 {
        let response = post_to(server, machine, &upload);
        assert_eq!(response.status(), 200);
        let report: Value = response.json().unwrap();
        upload = upload.write(report["preview"].as_str().unwrap());
        answers.push(report);
    }
    answers.pop().unwrap()
}

/// The operator's `erase` command, run while no server holds `db`.
#[allow(
    clippy::disallowed_methods,
    reason = "the test stands in for the operator's `erase` command, run with the server stopped"
)]
fn erase(db: &Path, target: &EraseTarget) -> EraseReport {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .build()
        .unwrap();
    runtime.block_on(async {
        let mut engine = memory_engine::MemoryEngine::builder(common::DIM)
            .path(db)
            .build()
            .unwrap();
        let report = engine.erase(target).await.unwrap();
        engine.close().await.unwrap();
        report
    })
}

/// An erased memory stays away when its file is sent again, unless the operator erased its
/// receipt too (#1188).
#[test]
fn an_erased_memory_comes_back_only_when_its_receipt_went_too() {
    for (with_receipt, stored, duplicate) in [(false, 0, 1), (true, 1, 0)] {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("memory.db");
        let upload = Upload::memory("feedback_tests_first.md", "2026-03-20T08:00:00Z");
        let facts = || -> Vec<i64> {
            let conn = rusqlite::Connection::open(&db).unwrap();
            let mut stmt = conn.prepare("SELECT id FROM facts").unwrap();
            let ids = stmt.query_map([], |r| r.get(0)).unwrap();
            ids.map(Result::unwrap).collect()
        };
        let denylist = dir.path().join("denylist");
        std::fs::write(&denylist, "").unwrap();
        let send = || {
            let mut server = ServerProcess::spawn(
                dir.path(),
                &[],
                &[(DENYLIST_VARIABLE, denylist.to_str().unwrap())],
            );
            server.wait_ready().unwrap();
            let report = write_to(&server, "laptop", &upload);
            assert!(server.terminate().success(), "{}", server.stderr());
            report
        };

        let first = send();
        assert_eq!(first["facts"]["items"][0]["outcome"], "created", "{first}");
        let ids = facts();
        assert_eq!(ids.len(), 1);
        let target = if with_receipt {
            EraseTarget::FactsWithReceipts(ids)
        } else {
            EraseTarget::Facts(ids)
        };
        assert_eq!(erase(&db, &target).deleted["facts"], 1);
        assert_eq!(facts(), [0; 0]);

        let again = send();
        assert_eq!(again["events"]["stored"], stored, "{again}");
        assert_eq!(again["events"]["duplicate"], duplicate, "{again}");
        assert_eq!(again["facts"]["created"], stored, "{again}");
        assert_eq!(facts().len(), usize::from(with_receipt), "{again}");
    }
}

/// The operator's `erase --machine`, with the server stopped, takes every row a machine's
/// uploads wrote, even when the machine's name is in the denylist; another machine's stay.
#[test]
fn erasing_a_machine_takes_its_imported_rows() {
    let dir = tempfile::tempdir().unwrap();
    let denylist = dir.path().join("denylist");
    std::fs::write(&denylist, "laptop\n").unwrap();
    let mut server = common::ServerProcess::spawn(
        dir.path(),
        &[],
        &[(DENYLIST_VARIABLE, denylist.to_str().unwrap())],
    );
    server.wait_ready().unwrap();
    let post = |machine: &str, upload: &Upload| write_to(&server, machine, upload);
    // Markers that hold no denylist literal: redaction leaves them whole.
    let (laptop, desktop) = ("zqxjvkpwqqalpha", "zqxjvkpwqqbravo");
    for (machine, marker) in [("laptop", laptop), ("desktop", desktop)] {
        let body = one_turn(&machine[..1], "/work/p", &|what| format!("{what} {marker}"));
        let write = post(machine, &Upload::transcript().body(body));
        assert_eq!(write["committed"], true);
        let memory = Upload::memory("user_role.md", "2026-03-20T08:00:00Z").body(format!(
            "---\nname: x\nmetadata:\n  type: user\n---\n{marker} memory\n"
        ));
        assert_eq!(post(machine, &memory)["committed"], true);
    }
    // The four tools' records and memories name the machine too (#1356).
    let content = json!({ "content": format!("{laptop} remembered") });
    let reply = server.tool("laptop", "remember", &content);
    assert_eq!(reply["result"]["isError"], false, "{reply}");
    assert!(server.terminate().success(), "{}", server.stderr());
    let db = dir.path().join("memory.db");
    let report = erase(&db, &EraseTarget::Machine("laptop".into()));

    assert!(report.purged, "{report:?}");
    let count = |sql: &str| -> i64 {
        rusqlite::Connection::open(&db)
            .unwrap()
            .query_row(sql, [], |r| r.get(0))
            .unwrap()
    };
    for (table, machine) in [
        ("events", "json_extract(payload, '$.machine')"),
        ("facts", "json_extract(metadata, '$.machine')"),
        ("lifecycle_receipts", "machine"),
        ("lifecycle_segments", "machine"),
        ("activities", "machine"),
    ] {
        let by = |name: &str| {
            count(&format!(
                "SELECT COUNT(*) FROM {table} WHERE {machine} = '{name}'"
            ))
        };
        assert_eq!(by("laptop"), 0, "{table}");
        assert!(by("desktop") > 0, "{table}");
    }
    assert_eq!(
        count("SELECT COUNT(*) FROM embed_queue"),
        3,
        "desktop's final message, summary and memory wait for their vectors"
    );
    for entry in std::fs::read_dir(dir.path()).unwrap() {
        let entry = entry.unwrap();
        if entry.file_name().to_string_lossy().starts_with("memory.db") {
            let bytes = std::fs::read(entry.path()).unwrap();
            assert!(!holds(&bytes, laptop.as_bytes()), "{:?}", entry.file_name());
        }
    }
}

/// A dry run writes nothing, and its report is the write's but for its mode and commit.
#[tokio::test]
async fn a_dry_run_writes_nothing_and_matches_the_write() {
    let server = TestServer::start_with_denylist(&[]).await;
    let before = table_counts(&server);

    let (status, dry) = send(&server, "laptop", &Upload::transcript()).await;

    assert_eq!(status, 200);
    assert_eq!(table_counts(&server), before, "nothing written");
    let preview = dry["preview"].as_str().unwrap();
    let (status, mut write) = send(&server, "laptop", &Upload::transcript().write(preview)).await;
    assert_eq!(status, 200);
    assert_ne!(table_counts(&server), before);
    assert_eq!(
        (&write["mode"], &write["committed"]),
        (&json!("write"), &json!(true))
    );
    write["mode"] = dry["mode"].clone();
    write["committed"] = dry["committed"].clone();
    assert_eq!(write, dry);
}

/// The cost of a large upload (#1026): a synthetic 50,000-event transcript, as a dry run and as
/// its write, on a store in `ME_LATENCY_DIR`, which must be a directory on disk (not tmpfs).
#[tokio::test]
#[ignore = "a timing, run by hand: ME_LATENCY_DIR=<dir on disk> cargo test --test backfill_upload backfill_upload_latency -- --ignored --nocapture"]
async fn backfill_upload_latency() {
    let parent = PathBuf::from(std::env::var("ME_LATENCY_DIR").expect("ME_LATENCY_DIR"));
    let server = TestServer::start_with_denylist_in(&["fixturehost"], &parent).await;
    let mut lines = Vec::new();
    let mut ms: i64 = 0;
    let mut at = || {
        ms += 7;
        (memory_engine::types::Timestamp::from_timestamp_millis(1_773_914_400_000 + ms).unwrap())
            .to_utc_millis()
    };
    // 10,000 turns of five events: a prompt, three tool calls and a final message.
    for turn in 0..10_000 {
        let cwd = "/work/fixture/p";
        lines.push(entry(
            &format!("p{turn}"),
            "user",
            &at(),
            cwd,
            &json!({ "message": { "content": format!("turn {turn}: change the parser") } }),
        ));
        for call in 0..3 {
            let id = format!("t{turn}-{call}");
            lines.push(entry(&format!("a{turn}-{call}"), "assistant", &at(), cwd, &json!({ "message": { "id": format!("m{turn}-{call}"), "content": [
                { "type": "tool_use", "id": id, "name": "Read", "input": { "file_path": format!("src/file{call}.rs") } },
            ], "stop_reason": "tool_use" } })));
            lines.push(entry(&format!("r{turn}-{call}"), "user", &at(), cwd, &json!({ "message": { "content": [
                { "type": "tool_result", "tool_use_id": id, "content": "fn parse() {}\n".repeat(20) },
            ] } })));
        }
        lines.push(entry(
            &format!("s{turn}"),
            "assistant",
            &at(),
            cwd,
            &json!({ "message": { "id": format!("f{turn}"), "content": [
            { "type": "text", "text": format!("Turn {turn} changed the parser.") },
        ], "stop_reason": "end_turn" } }),
        ));
    }
    let upload = Upload::transcript().body(lines.join("\n").into_bytes());

    let started = std::time::Instant::now();
    let (status, dry) = send(&server, "laptop", &upload).await;
    let dry_run = started.elapsed();
    assert_eq!(status, 200);
    assert_eq!(dry["events"]["stored"], 50_000);
    let preview = dry["preview"].as_str().unwrap().to_owned();
    let started = std::time::Instant::now();
    let (status, write) = send(&server, "laptop", &upload.clone().write(&preview)).await;
    let committed = started.elapsed();
    assert_eq!((status, &write["committed"]), (200, &json!(true)));
    println!(
        "backfill_upload_latency: {} bytes, 50,000 events: dry run {dry_run:?}, write {committed:?}",
        upload.body.len()
    );
}

/// A prompt the capture contract does not keep is reported under its own counter, never among the
/// refusals, and a human prompt that mentions the marker still imports (#1171).
#[tokio::test]
async fn a_prompt_the_engine_skips_is_reported() {
    let server = TestServer::start_with_denylist(&[]).await;
    let body = br#"{"type":"user","uuid":"u1","sessionId":"s1","timestamp":"2026-03-19T10:00:00.000Z","message":{"content":"<task-notification>\n<task-id>t1</task-id>\n"}}
{"type":"user","uuid":"u2","sessionId":"s1","timestamp":"2026-03-19T10:00:01.000Z","message":{"content":"why did <task-notification> land there?"}}
"#
    .to_vec();
    let upload = Upload::of("transcript", "projects/-work-fixture-p/s1.jsonl", body);

    let (status, report) = send(&server, "laptop", &upload).await;
    assert_eq!(status, 200, "{report}");
    assert_eq!(
        report["events"]["skipped"]["task-notification"], 1,
        "the engine's skip is counted by its reason: {report}"
    );
    assert_eq!(
        report["events"]["refused"],
        json!({}),
        "a skip is not a refusal: {report}"
    );
    assert_eq!(
        report["census"]["skipped"],
        json!({}),
        "the reader holds no copy of the prefix rule: {report}"
    );
    assert_eq!(
        report["events"]["stored"], 1,
        "the human prompt stores: {report}"
    );

    // A dry run and its write agree, skipped item included.
    let preview = report["preview"].as_str().unwrap().to_owned();
    let (status, write) = send(&server, "laptop", &upload.write(&preview)).await;
    assert_eq!(status, 200, "{write}");
    assert_eq!(
        write["events"]["skipped"]["task-notification"], 1,
        "{write}"
    );
}

/// What the route answered: the status, the `Cache-Control` it set, and the JSON body.
async fn send_with_cache(
    server: &TestServer,
    machine: &str,
    upload: &Upload,
) -> (u16, Option<String>, Value) {
    let mut request = server
        .client
        .post(format!("{}/backfill/uploads", server.url))
        .bearer_auth(token(machine))
        .body(upload.body.clone());
    for (name, value) in &upload.headers {
        request = request.header(name, value);
    }
    let response = request.send().await.unwrap();
    let status = response.status().as_u16();
    let cache = response
        .headers()
        .get("cache-control")
        .and_then(|value| value.to_str().ok())
        .map(str::to_owned);
    let text = response.text().await.unwrap();
    (
        status,
        cache,
        serde_json::from_str(&text).unwrap_or(Value::Null),
    )
}

/// An opted-in dry run samples the event texts it would store (#1170): bounded, redacted, and
/// the only difference from the same dry run without the header, which is never cached.
#[tokio::test]
async fn a_dry_run_samples_its_event_texts_only_when_asked() {
    let server = TestServer::start_with_denylist(&[]).await;
    let before = table_counts(&server);
    let asked = Upload::transcript().header("ME-Backfill-Event-Sample", "1");

    let (status, cache, sampled) = send_with_cache(&server, "laptop", &asked).await;
    assert_eq!(status, 200, "{sampled}");
    assert_eq!(
        cache.as_deref(),
        Some("no-store"),
        "a sample is never cached"
    );
    let sample = sampled["event_sample"].as_array().expect("the field");
    assert!(!sample.is_empty() && sample.len() <= 8, "{sample:?}");
    let mut kinds = BTreeSet::new();
    for entry in sample {
        assert!(entry["line"].as_u64().unwrap_or(0) >= 1, "{entry}");
        let kind = entry["kind"].as_str().expect("a kind");
        kinds.insert(kind.to_owned());
        match kind {
            "prompt" => {
                let text = entry["text"].as_str().expect("the text");
                assert!(
                    !text.is_empty() && text.len() <= 512,
                    "{} bytes",
                    text.len()
                );
                assert!(entry.get("input").is_none() && entry.get("result").is_none());
            }
            "tool_use" => {
                assert!(entry.get("text").is_none());
                assert!(
                    entry.get("input").is_some() || entry.get("result").is_some(),
                    "a tool entry holds a text: {entry}"
                );
                for field in ["input", "result"] {
                    if let Some(text) = entry.get(field).and_then(Value::as_str) {
                        assert!(text.len() <= 512, "{field}: {} bytes", text.len());
                    }
                }
            }
            other => panic!("kind {other}"),
        }
    }
    assert!(
        kinds.contains("prompt") && kinds.contains("tool_use"),
        "{kinds:?}"
    );

    // Without the header: no field, no no-store, and otherwise the very same dry run.
    let (status, cache, plain) = send_with_cache(&server, "laptop", &Upload::transcript()).await;
    assert_eq!(status, 200, "{plain}");
    assert!(plain.get("event_sample").is_none());
    assert_eq!(cache, None, "the ordinary report keeps its caching");
    let mut without = sampled.clone();
    without.as_object_mut().unwrap().remove("event_sample");
    assert_eq!(plain, without, "the sample changes nothing else");
    assert_eq!(table_counts(&server), before, "both dry runs wrote nothing");
}

/// A sample belongs to the request that asked for it: another token's upload of the same source
/// never returns it, an unauthenticated one is refused, and a body that differs is sampled from
/// its own texts alone.
#[tokio::test]
async fn a_sample_goes_only_to_the_requesting_upload() {
    let server = TestServer::start_with_denylist(&[]).await;
    let source = "projects/-work-fixture-p/independent.jsonl";
    let ours = one_turn("laptop", "/work/fixture/p", &|_| {
        "laptop marker 4a1c".to_owned()
    });
    let theirs = one_turn("desktop", "/work/fixture/p", &|_| {
        "desktop marker 9b2d".to_owned()
    });
    let laptop = Upload::of("transcript", source, ours).header("ME-Backfill-Event-Sample", "1");
    let desktop = Upload::of("transcript", source, theirs).header("ME-Backfill-Event-Sample", "1");

    let (status, _, mine) = send_with_cache(&server, "laptop", &laptop).await;
    assert_eq!(status, 200, "{mine}");
    let (status, _, other) = send_with_cache(&server, "desktop", &desktop).await;
    assert_eq!(status, 200, "{other}");
    let mine = mine["event_sample"].to_string();
    let other = other["event_sample"].to_string();
    assert!(mine.contains("laptop marker 4a1c"), "{mine}");
    assert!(!mine.contains("desktop marker 9b2d"), "{mine}");
    assert!(other.contains("desktop marker 9b2d"), "{other}");
    assert!(!other.contains("laptop marker 4a1c"), "{other}");

    // No token, no sample: the Bearer layer answers first.
    let response = server
        .client
        .post(format!("{}/backfill/uploads", server.url))
        .body(laptop.body.clone())
        .header("ME-Harness", "claude-code")
        .header("ME-Backfill-Kind", "transcript")
        .header("ME-Backfill-Mode", "dry-run")
        .header("ME-Backfill-Source", source)
        .header("ME-Client-Version", "0.1.0")
        .header("ME-Backfill-Event-Sample", "1")
        .send()
        .await
        .unwrap();
    assert_eq!(response.status().as_u16(), 401);
    assert!(!response.text().await.unwrap().contains("event_sample"));
}

/// A write never samples, whatever the header holds, and the dry run's preview still binds it:
/// a sampled dry run's preview writes its effects, and a changed body under that preview is 412
/// with no new row.
#[tokio::test]
async fn a_write_ignores_the_sample_header() {
    let server = TestServer::start_with_denylist(&[]).await;
    let asked = Upload::transcript().header("ME-Backfill-Event-Sample", "1");
    let (status, _, dry) = send_with_cache(&server, "laptop", &asked).await;
    assert_eq!(status, 200, "{dry}");
    let preview = dry["preview"].as_str().unwrap().to_owned();

    let (status, cache, write) =
        send_with_cache(&server, "laptop", &asked.clone().write(&preview)).await;
    assert_eq!(status, 200, "{write}");
    assert_eq!(write["committed"].as_bool(), Some(true), "{write}");
    assert!(write.get("event_sample").is_none(), "a write never samples");
    assert_eq!(cache, None);

    let before = rows(&server);
    let mut changed = transcript();
    changed.push(b'\n');
    changed.extend_from_slice(
        entry(
            "u-late",
            "user",
            "2026-03-19T11:00:00.000Z",
            "/work/fixture/p",
            &json!({ "message": { "content": "a prompt the dry run never saw" } }),
        )
        .as_bytes(),
    );
    let stale = asked.write(&preview).body(changed);
    let (status, _, refused) = send_with_cache(&server, "laptop", &stale).await;
    assert_eq!(status, 412, "{refused}");
    assert_eq!(rows(&server), before, "a 412 writes nothing");
}

/// The opt-in header follows the dry run's 400 contract: a value other than a lone `1`, a
/// repeated header or an overlong one is refused from the headers alone, before any body byte.
#[tokio::test]
async fn a_malformed_sample_header_is_refused_before_the_body() {
    let server = TestServer::start_with_denylist(&[]).await;
    let ok = Upload::transcript();
    // HTTP trims surrounding whitespace, so only a visible value can be malformed on the wire.
    for value in ["", "0", "true", "01"] {
        let bad = ok.clone().header("ME-Backfill-Event-Sample", value);
        let (status, body) = send(&server, "laptop", &bad).await;
        assert_eq!(
            (status, body["error"].as_str()),
            (400, Some("ME-Backfill-Event-Sample")),
            "{value:?}"
        );
        assert_eq!(
            status_from_headers(&server, &bad, bad.body.len() as u64).await,
            400,
            "{value:?}: an answer before any body byte"
        );
    }
    let repeated = ok
        .clone()
        .header("ME-Backfill-Event-Sample", "1")
        .repeated("ME-Backfill-Event-Sample");
    let (status, body) = send(&server, "laptop", &repeated).await;
    assert_eq!(
        (status, body["error"].as_str()),
        (400, Some("ME-Backfill-Event-Sample"))
    );
    let long = ok.header("ME-Backfill-Event-Sample", &"1".repeat(4097));
    assert_eq!(send(&server, "laptop", &long).await.0, 400);
}

/// The whole report of each kind of upload, preview included, as `main` gave it before the readers
/// handed their items over one at a time (#1189).
#[tokio::test]
async fn the_reports_of_the_checked_in_uploads_are_pinned() {
    let seed = |name: &str| {
        let repo = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
        std::fs::read(repo.join("fuzz/seeds/backfill_upload").join(name)).unwrap()
    };
    let subagent_source =
        format!("projects/-work-fixture-p/{SESSION}/subagents/agent-a3c91f2.jsonl");
    let uploads = [
        (
            "main",
            Upload::transcript(),
            "7550fac3fb140d5138c660d625f0ada59d047ca9234c9586315344d281859f10",
        ),
        (
            "resumed",
            Upload::resumed(),
            "6342f52bc8232ffcc1721674b262b68494471ded4fd45c65686bd0d6607a6b77",
        ),
        (
            "subagent",
            Upload::of("transcript", &subagent_source, subagent()),
            "089ac37ca167a2459d5bcd94d9e4d75268ab738bb5cf3ec50ab1a00fe904f3dc",
        ),
        (
            "memory-file",
            Upload::memory("feedback_tests_first.md", "2026-03-20T08:00:00Z"),
            "2696f114bd11426e43f95b9631a33f30909bb605a4c84370a3973af21356945b",
        ),
        (
            "claude-mem",
            Upload::of(
                "claude-mem",
                "stores/claude-mem.jsonl",
                seed("claude-mem-claude-mem-8ed3f6ad685b.jsonl"),
            ),
            "5ee637af9f32dd9c0fddb409a88e837cdc8e9231a0af7be88aa67d05955d9635",
        ),
        (
            "claude-memory",
            Upload::of(
                "claude-memory",
                "stores/claude-memory.jsonl",
                seed("claude-memory-claude-memory-e912c1261d47.jsonl"),
            ),
            "dd4cec3a6004c42120aba1ec0352283d89f1ee7db84bc5ba411c640fcef9a0fe",
        ),
    ];
    let server = TestServer::start_with_denylist(&["fixture-host"]).await;
    let mut changed = Vec::new();
    for (name, upload, want) in uploads {
        let (status, report) = send(&server, "laptop", &upload).await;
        assert_eq!(status, 200, "{name}: {report}");
        let got = Sha256::digest(report.to_string().as_bytes())
            .iter()
            .fold(String::new(), |hex, byte| format!("{hex}{byte:02x}"));
        if got != want {
            changed.push(format!("{name}: {got}\n{report}"));
        }
    }
    assert!(changed.is_empty(), "{}", changed.join("\n\n"));
}

/// The event IDs a reader mints, in order: the sample's ranking key must not move between two
/// reads of one file, for any of the four reader kinds.
fn reading_ids(mapped: memory_engine_mcp::adapters::Mapped) -> Vec<String> {
    mapped
        .items
        .into_iter()
        .map(|item| match item {
            memory_engine::types::lifecycle::ImportItem::Event(event) => event.event_id,
            memory_engine::types::lifecycle::ImportItem::Memory(memory) => memory.event_id,
        })
        .collect()
}

#[test]
fn every_reader_mints_stable_event_ids_for_the_sample_ranking() {
    let repo = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let seeds = repo.join("fuzz/seeds/backfill_upload");
    let mtime = memory_engine::types::Timestamp::from_timestamp(1_773_914_400, 0).unwrap();
    let bodies: [(&str, Vec<u8>); 4] = [
        ("transcript", transcript()),
        ("memory-file", memory_file("feedback_tests_first.md")),
        (
            "claude-mem",
            std::fs::read(seeds.join("claude-mem-claude-mem-8ed3f6ad685b.jsonl")).unwrap(),
        ),
        (
            "claude-memory",
            std::fs::read(seeds.join("claude-memory-claude-memory-e912c1261d47.jsonl")).unwrap(),
        ),
    ];
    for (kind, body) in bodies {
        let read = || match kind {
            "transcript" => memory_engine_mcp::adapters::claude_code::transcript::read(&body),
            "memory-file" => memory_engine::bootstrap::read_memory_file(
                "feedback_tests_first.md",
                "user:alice/project:p",
                &body,
                mtime,
            ),
            "claude-mem" => claude_mem::read(&body),
            _ => claude_memory::read(&body),
        };
        let first = reading_ids(read().unwrap());
        let second = reading_ids(read().unwrap());
        assert!(!first.is_empty(), "{kind} minted no event");
        assert_eq!(first, second, "{kind}: the reader's event IDs are stable");
    }
}

/// A sampled text is never logged (#1170): the upload's positive log line is there, and the
/// marker the reviewer asked for appears in the answer alone.
#[test]
fn a_sampled_text_never_reaches_the_log() {
    let dir = tempfile::tempdir().unwrap();
    let denylist = dir.path().join("denylist.txt");
    std::fs::write(&denylist, "").unwrap();
    let mut server = ServerProcess::spawn(
        dir.path(),
        &[],
        &[("ME_REDACT_DENYLIST_FILE", denylist.to_str().unwrap())],
    );
    server.wait_ready().unwrap();
    let marker = "sample-log-marker 7f3c1a";
    let body = one_turn("log", "/work/fixture/p", &|_| marker.to_owned());
    let client = reqwest::blocking::Client::builder()
        .timeout(Duration::from_secs(10))
        .build()
        .unwrap();
    let response = client
        .post(format!("{}/backfill/uploads", server.url()))
        .bearer_auth(token("laptop"))
        .header("ME-Harness", "claude-code")
        .header("ME-Backfill-Kind", "transcript")
        .header("ME-Backfill-Mode", "dry-run")
        .header("ME-Backfill-Source", "projects/-work-fixture-p/log.jsonl")
        .header("ME-Client-Version", "0.1.0")
        .header("ME-Backfill-Event-Sample", "1")
        .header("ME-Project-Root", "/work/fixture/p")
        .header("ME-Project-Dev-Root", "/work/fixture")
        .header("ME-Project-Origin-Url", "https://example.com/example/p.git")
        .body(body)
        .send()
        .unwrap();
    assert_eq!(response.status().as_u16(), 200);
    let report: Value = response.json().unwrap();
    assert!(
        report["event_sample"].to_string().contains(marker),
        "the sample is in the answer: {report}"
    );

    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    loop {
        let log = server.stderr();
        if log.contains("backfill upload") {
            assert!(!log.contains(marker), "the sample text was logged:\n{log}");
            break;
        }
        assert!(std::time::Instant::now() < deadline, "no log line:\n{log}");
        std::thread::sleep(Duration::from_millis(50));
    }
}

#[tokio::test]
async fn chrono_era_backfill_replay() {
    const EVENT_ID: &str = "bf.b241ff2b-30f3-45c1-8a6d-1d32a35e3b4f.p";
    const DIGEST: &str = "2d47ad256510bc2b9f9c15e52f5c61d43e499a776a0e469614a9628e4d097773";
    const FRESH_PREVIEW: &str = "9699d8f91584da5497eb6c48d373c088f82b6716581e94c6f127466e957797bd";
    const REPLAY_PREVIEW: &str = "014eaa499185ca3988dd77903e8e95da10a65d5d5f94cc39703005969a3a6849";

    let body = transcript();
    let prompt = body.split_inclusive(|&byte| byte == b'\n').nth(1).unwrap();
    let source: Value = serde_json::from_slice(prompt).unwrap();
    assert_eq!(source["timestamp"], "2026-03-19T10:00:00.120Z");
    let upload = Upload::transcript().body(prompt);
    let fresh = TestServer::start_with_denylist(&[]).await;
    let (status, dry) = send(&fresh, "laptop", &upload).await;
    assert_eq!(status, 200, "{dry}");
    assert_eq!(dry["preview"], FRESH_PREVIEW);
    let server =
        TestServer::start_from_snapshot(&fixtures_dir().join("chrono-era-backfill.json")).await;

    let events = imported_events(&server);
    assert_eq!(events.len(), 1);
    assert_eq!(events[0]["event_id"], EVENT_ID);
    assert_eq!(events[0]["time"], "2026-03-19T10:00:00Z");
    assert_eq!(events[0]["seq"], 120_000);
    let receipt: (String, String, String) = rusqlite::Connection::open(server.db())
        .unwrap()
        .query_row(
            "SELECT event_id, lower(hex(body_sha256)), received_at FROM lifecycle_receipts",
            [],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .unwrap();
    assert_eq!(receipt.0, EVENT_ID);
    assert_eq!(receipt.1, DIGEST);
    assert_eq!(receipt.2, "2026-03-19T10:00:01.123400Z");

    let before = table_counts(&server);
    let (dry, write) = dry_run_then_write(&server, &upload).await;
    assert_eq!(dry["preview"], REPLAY_PREVIEW);
    assert_eq!(
        dry["body"]["sha256"],
        "90f02740838c4f9edcad5a353eb8a332baafb247f7ca8bc3e74660e47f480649"
    );
    for report in [dry, write] {
        assert_eq!(report["events"]["duplicate"], 1, "{report}");
        assert_eq!(report["events"]["collision"], 0, "{report}");
        assert_eq!(report["events"]["stored"], 0, "{report}");
        assert_eq!(report["facts"]["items"], json!([]));
    }
    assert_eq!(imported_events(&server), events);
    assert_eq!(table_counts(&server), before);
}

/// Each start leaves in the store what became of the list, in place of the start before, and warns
/// only of a list that was named and cannot be read (#1356).
#[test]
fn each_start_records_what_became_of_the_list() {
    use memory_engine::DenylistState;

    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("memory.db");
    let list = |name: &str, text: &str| {
        let path = dir.path().join(name);
        std::fs::write(&path, text).unwrap();
        Some(path)
    };
    let unreadable = DenylistState::Unreadable;
    let names = |in_effect, ignored| DenylistState::Names { in_effect, ignored };
    let cases = [
        (list("two", "orion-host\nlyra-host\n"), names(2, 0)),
        (list("short", "orion-host\nBob\n"), names(1, 1)),
        (list("none", "# none\n"), DenylistState::Empty),
        (None, DenylistState::NotSet),
        (Some(dir.path().to_path_buf()), unreadable),
        (Some(dir.path().join("absent")), unreadable),
    ];
    let mut previous = None;
    for (file, expected) in cases {
        let env: Vec<(&str, &str)> = file
            .iter()
            .map(|f| (DENYLIST_VARIABLE, f.to_str().unwrap()))
            .collect();
        let mut server = ServerProcess::spawn(dir.path(), &[], &env);
        server.wait_ready().unwrap();
        let log = server.stderr();
        assert_eq!(
            log.contains("WARN"),
            expected == unreadable,
            "{expected:?}: {log}"
        );
        let record = memory_engine::read_denylist_state(&db).unwrap().unwrap();
        assert_eq!(record.denylist, expected, "{log}");
        assert!(previous < Some(record.started_at), "{expected:?}");
        previous = Some(record.started_at);
        let upload = Upload::memory("feedback_tests_first.md", "2026-03-20T08:00:00Z");
        let refused = matches!(expected, DenylistState::NotSet | DenylistState::Unreadable);
        let status = post_to(&server, "laptop", &upload).status();
        assert_eq!(status == 503, refused, "{expected:?}: {status}");
        assert!(server.terminate().success(), "{}", server.stderr());
    }
}

/// A memory file's date that cannot be read is logged by its field alone: the log holds no text of
/// a file, which no rule has judged there.
#[test]
fn an_unreadable_date_is_logged_without_its_value() {
    let dir = tempfile::tempdir().unwrap();
    let list = dir.path().join("denylist");
    std::fs::write(&list, "").unwrap();
    let mut server = ServerProcess::spawn(
        dir.path(),
        &[],
        &[
            (DENYLIST_VARIABLE, list.to_str().unwrap()),
            ("RUST_LOG", "memory_engine_mcp=info,memory_engine=warn"),
        ],
    );
    server.wait_ready().unwrap();
    let upload = Upload::memory("feedback_tests_first.md", "2026-03-20T08:00:00Z")
        .body("---\nname: note\ndate: the-day-of-orion\n---\nTabs, not spaces.\n");
    write_to(&server, "laptop", &upload);
    assert!(server.terminate().success());
    let log = server.stderr();
    assert!(log.contains("unparseable frontmatter date"), "{log}");
    assert!(!log.contains("the-day-of-orion"), "{log}");
}
