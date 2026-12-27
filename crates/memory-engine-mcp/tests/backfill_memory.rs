//! What an upload costs the server in memory (#1189). Linux only: `/proc` gives the peak of
//! another process, which macOS gives to `unsafe` code alone.
#![cfg(target_os = "linux")]

mod common;

use std::time::Duration;

use common::{ServerProcess, token};
use serde_json::{Value, json};

/// The body's size, large beside what the server holds anyway.
const BODY_BYTES: usize = 32_000_000;

/// The most the peak may grow over the idle server: two and a half bodies. It grew by 6.5 when the
/// server held every entry, and grows by 1.6 with one at a time (#1189): the body and what the
/// store would write. Another copy of the body goes over.
const BUDGET: usize = BODY_BYTES / 2 * 5;

/// `field` of `/proc/<pid>/status`, in bytes.
fn status(server: &ServerProcess, field: &str) -> usize {
    let status = std::fs::read_to_string(format!("/proc/{}/status", server.child.id())).unwrap();
    let line = status.lines().find(|l| l.starts_with(field)).unwrap();
    let kib: usize = line.split_whitespace().nth(1).unwrap().parse().unwrap();
    kib * 1024
}

/// A synthetic transcript of [`BODY_BYTES`]: turns of one prompt, ten tool calls and a final
/// message. Most of it is tool results of 1 to 30 KB, each written twice, as Claude Code does.
fn transcript() -> Vec<u8> {
    const RESULTS: [usize; 5] = [1_000, 2_000, 5_000, 30_000, 2_000];
    let words = "the parser reads one line and keeps what the next step needs ".repeat(600);
    let mut body = String::new();
    let mut entries = 0;
    let mut entry = |body: &mut String, kind: &str, rest: Value| {
        let mut line = json!({
            "type": kind,
            "uuid": format!("00000000-0000-4000-8000-{entries:012}"),
            "sessionId": "11111111-1111-4111-8111-111111111111",
            "timestamp": format!(
                "2026-03-{:02}T{:02}:{:02}:{:02}.000Z",
                1 + entries / 86_400,
                entries / 3_600 % 24,
                entries / 60 % 60,
                entries % 60
            ),
            "cwd": "/work/fixture/p",
            "version": "2.1.296",
        });
        line.as_object_mut()
            .unwrap()
            .extend(rest.as_object().unwrap().clone());
        body.push_str(&line.to_string());
        body.push('\n');
        entries += 1;
        entries
    };
    while body.len() < BODY_BYTES {
        let prompt = json!({ "message": { "content": &words[..900] } });
        entry(&mut body, "user", prompt);
        for call in 0..10 {
            let id = format!("call-{}-{call}", body.len());
            let said = json!({ "message": {
                "id": format!("message-{id}"),
                "stop_reason": "tool_use",
                "content": [
                    { "type": "text", "text": &words[..400] },
                    { "type": "tool_use", "id": id, "name": "Bash", "input": { "command": &words[..700] } },
                ],
            } });
            entry(&mut body, "assistant", said);
            let result = &words[..RESULTS[call % RESULTS.len()]];
            let done = json!({
                "message": { "content": [{ "type": "tool_result", "tool_use_id": id, "content": result }] },
                "toolUseResult": { "stdout": result, "stderr": "" },
            });
            entry(&mut body, "user", done);
        }
        let last = json!({ "message": {
            "id": format!("message-{}", body.len()),
            "stop_reason": "end_turn",
            "content": [{ "type": "text", "text": &words[..2_000] }],
        } });
        entry(&mut body, "assistant", last);
    }
    body.into_bytes()
}

#[test]
fn a_transcript_upload_needs_little_more_than_its_body() {
    let dir = tempfile::tempdir().unwrap();
    let denylist = dir.path().join("denylist");
    std::fs::write(&denylist, "").unwrap();
    let denylist = ("ME_REDACT_DENYLIST_FILE", denylist.to_str().unwrap());
    let mut server = ServerProcess::spawn(dir.path(), &[], &[denylist]);
    server.wait_ready().unwrap();
    let body = transcript();
    let bytes = body.len();
    let idle = status(&server, "VmRSS:");

    let answer = reqwest::blocking::Client::builder()
        .timeout(Duration::from_secs(900))
        .build()
        .unwrap()
        .post(format!("{}/backfill/uploads", server.url()))
        .bearer_auth(token("laptop"))
        .header("ME-Harness", "claude-code")
        .header("ME-Backfill-Kind", "transcript")
        .header("ME-Backfill-Mode", "dry-run")
        .header("ME-Backfill-Source", "projects/-work-fixture-p/s.jsonl")
        .header("ME-Client-Version", "0.1.0")
        .body(body)
        .send()
        .unwrap();

    let code = answer.status();
    let report: Value = serde_json::from_str(&answer.text().unwrap()).unwrap();
    assert_eq!(code, 200, "{report}");
    assert!(report["events"]["stored"].as_u64().unwrap() > 1_000);
    let growth = status(&server, "VmHWM:") - idle;
    println!("a body of {bytes} bytes grew the server's peak by {growth}");
    assert!(
        growth < BUDGET,
        "a body of {bytes} bytes grew the server's peak by {growth}, over {BUDGET}"
    );
}
