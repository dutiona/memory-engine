//! `POST /lifecycle/memory-files` (#1432): a project's memory folder kept in step with the store.

use memory_engine::types::FactType;
use serde_json::json;

mod common;

use common::{Fixture, TestServer, at, event, fixture};

const PATH: &str = "/lifecycle/memory-files";
const PROJECT_HOME: &str = "user:alice/project:example.com%2Fexample%2Fproj";

/// The body of a folder that holds `files`, each `(name as sent, text)`.
fn folder(files: &[(&str, &[u8])]) -> Vec<u8> {
    let mut body = format!("files {}\n", files.len()).into_bytes();
    for (name, text) in files {
        body.extend(format!("{name} {} 2027-01-02T09:00:00Z\n", text.len()).bytes());
        body.extend(*text);
        body.push(b'\n');
    }
    body
}

/// A sending read `secs` into the client's clock.
fn sending(secs: i64, body: impl Into<Vec<u8>>) -> Fixture {
    event("session-end", "files-1", secs, 0)
        .header("ME-Memory-Folder", "0a1b")
        .body(body)
}

async fn send(server: &TestServer, secs: i64, files: &[(&str, &[u8])]) {
    let posted = server
        .post_to(PATH, "laptop", &sending(secs, folder(files)))
        .await;
    assert!(posted.is(204, Some("in-step")), "{posted:?}");
}

/// The active memories as `(file, text, source, machine, home)`, by file.
fn current(server: &TestServer) -> Vec<(String, String, String, String, String)> {
    let conn = rusqlite::Connection::open(server.db()).unwrap();
    let mut stmt = conn
        .prepare(
            "SELECT f.metadata ->> '$.file', f.content, f.metadata ->> '$.source',
                    f.metadata ->> '$.machine', s.label
               FROM facts f JOIN scopes s ON s.id = f.scope_id
              WHERE f.t_expired IS NULL AND f.metadata ->> '$.file' IS NOT NULL
              ORDER BY f.metadata ->> '$.file', f.id",
        )
        .unwrap();
    stmt.query_map([], |r| {
        Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?))
    })
    .unwrap()
    .map(Result::unwrap)
    .collect()
}

fn names(server: &TestServer) -> Vec<String> {
    current(server).into_iter().map(|row| row.0).collect()
}

#[tokio::test]
async fn a_folder_is_filed_under_its_project_and_machine_and_found_by_recall() {
    let server = TestServer::start().await;
    let note =
        b"---\nname: reef\nmetadata:\n  type: feedback\n---\nThe kestrel nests on the reef.\n";
    let sent: &[(&str, &[u8])] = &[
        ("a%20quote%22and%5C.md", b"One line."),
        ("reef.md", note),
        ("MEMORY.md", b"- [reef](reef.md)\n"),
        ("activity.md", b"- [2027-01-02 09:00] a commit\n"),
        ("stub.md", b"---\nname: stub\n---\n"),
    ];
    send(&server, 0, sent).await;
    let held = current(&server);
    assert_eq!(held.len(), 2, "{held:?}");
    assert_eq!(held[0].0, "a quote\"and\\.md");
    let (_, text, source, machine, home) = &held[1];
    assert_eq!(text, "The kestrel nests on the reef.");
    assert_eq!(
        (source.as_str(), machine.as_str()),
        ("memory-file", "laptop")
    );
    assert!(home.starts_with("project:"), "{home}");
    server.wait_drained().await;
    let found = json!({ "query": "kestrel nests reef" });
    let call = server
        .call_with(
            "laptop",
            &[(
                "ME-Project-Origin-Url",
                b"https://example.com/example/proj.git",
            )],
            "recall",
            found,
        )
        .await;
    assert!(call.to_string().contains("nests on the reef"), "{call}");
}

#[tokio::test]
async fn a_changed_and_a_deleted_file_are_followed_and_an_older_sending_is_not() {
    let server = TestServer::start().await;
    send(&server, 0, &[("a.md", b"one"), ("b.md", b"two")]).await;
    send(&server, 20, &[("a.md", b"one, now")]).await;
    assert_eq!(names(&server), ["a.md"]);
    assert_eq!(current(&server)[0].1, "one, now");
    // Not a 204: the client would take the folder for confirmed.
    let late = sending(10, folder(&[("a.md", b"late"), ("b.md", b"two")]));
    assert!(server.post_to(PATH, "laptop", &late).await.is(409, None));
    assert_eq!(current(&server)[0].1, "one, now");
    send(&server, 30, &[]).await;
    assert!(names(&server).is_empty(), "the last file was deleted");
}

/// A bad file is refused and the others go on; what the store holds of it stays.
#[tokio::test]
async fn a_file_that_cannot_be_stored_keeps_its_earlier_memory() {
    let server = TestServer::start().await;
    send(&server, 0, &[("a.md", b"one"), ("b.md", b"two")]).await;
    let long = "x".repeat(2 * 1024 * 1024);
    let sent: &[(&str, &[u8])] = &[
        ("a.md", b"\xff\xfe"),
        ("b.md", long.as_bytes()),
        ("c.md", b"three"),
        // Names that no memory can hold: Latin-1, a line feed, a C1 control.
        ("caf%E9.md", b"four"),
        ("caf%25E9.md", b"a name that reads like the one above"),
        ("a%0Ab.md", b"five"),
        ("a%C2%80.md", b"six"),
    ];
    send(&server, 10, sent).await;
    let texts: Vec<String> = current(&server).into_iter().map(|row| row.1).collect();
    assert_eq!(texts.len(), 4, "{texts:?}");
    assert_eq!(texts[..2], ["one", "two"]);
    let known = memory_engine::read_memory_folders(&server.db()).unwrap();
    let folder = known["laptop"].folders.values().next().unwrap();
    assert_eq!((folder.files, folder.refused), (2, 5));
}

/// A machine token in a file goes as it goes from a message, in the text and in the file's name.
#[tokio::test]
async fn a_secret_is_redacted_and_the_file_stays_one_file() {
    let server = TestServer::start_with_denylist(&["hiddenname"]).await;
    let text = format!("the key is {}", common::machine_token());
    for (secs, tail) in [(0, ""), (10, " still")] {
        let text = format!("{text}{tail}");
        send(&server, secs, &[("hiddenname.md", text.as_bytes())]).await;
    }
    // Refused now, the file is still known by its redacted name: its memory stays.
    send(&server, 20, &[("hiddenname.md", b"\xff")]).await;
    let held = current(&server);
    assert_eq!(held.len(), 1, "{held:?}");
    assert!(!format!("{held:?}").contains("hiddenname"), "{held:?}");
    for (table, bytes) in common::store_bytes(&server) {
        let secret = common::machine_token();
        assert!(!common::holds(&bytes, secret.as_bytes()), "{table}");
    }
}

#[tokio::test]
async fn a_body_off_its_form_writes_nothing() {
    let server = TestServer::start().await;
    send(&server, 0, &[("a.md", b"one")]).await;
    let line = "a.md 3 2027-01-02T09:00:00Z\none\n";
    let named = |name: &str| format!("files 1\n{name} 3 2027-01-02T09:00:00Z\none\n");
    let bad = [
        String::new(),
        "files\n".into(),
        "files 0".into(),
        "files +0\n".into(),
        "files 1\n".into(),
        format!("files 0\n{line}"),
        format!("files 2\n{line}"),
        format!("files 2\n{line}{line}"),
        "files 1\na.md 4 2027-01-02T09:00:00Z\none\n".into(),
        "files 1\na.md 2 2027-01-02T09:00:00Z\none\n".into(),
        "files 1\na.md 18446744073709551615 2027-01-02T09:00:00Z\none\n".into(),
        "files 1\na.md 3 yesterday\none\n".into(),
        "files 1\na.md 3 2027-01-02T09:00:00Z more\none\n".into(),
        named(""),
        named("."),
        named(".."),
        named("../a.md"),
        named("sub%2Fa.md"),
        named("a%ZZ.md"),
        "too-large".into(),
    ];
    for body in bad {
        let posted = server
            .post_to(PATH, "laptop", &sending(10, body.clone()))
            .await;
        assert!(posted.is(422, None), "{body:?}: {posted:?}");
    }
    assert_eq!(current(&server)[0].1, "one");
}

#[tokio::test]
async fn a_session_without_a_project_and_another_harness_are_refused() {
    let server = TestServer::start().await;
    let whole = sending(0, folder(&[("a.md", b"one")]));
    let keyless = ["Root", "Dev-Root", "Origin-Url", "Branch"]
        .iter()
        .fold(whole.clone(), |f, n| f.without(&format!("ME-Project-{n}")));
    for refused in [keyless, whole.header("ME-Harness", "other")] {
        assert!(server.post_to(PATH, "laptop", &refused).await.is(422, None));
    }
    for name in ["", "0A1B", "../x", &"a".repeat(65)] {
        let sent = sending(0, folder(&[("a.md", b"one")])).header("ME-Memory-Folder", name);
        let posted = server.post_to(PATH, "laptop", &sent).await;
        assert!(posted.is(400, None), "{name}: {posted:?}");
    }
    assert_eq!(server.fact_count().await, 0);
}

/// Two checkouts of one repository have a folder each, and neither touches the other's files.
#[tokio::test]
async fn a_second_checkout_keeps_its_own_files() {
    let server = TestServer::start().await;
    send(&server, 10, &[("a.md", b"one")]).await;
    let clone = sending(0, folder(&[("b.md", b"two")])).header("ME-Memory-Folder", "ffff");
    assert!(
        server
            .post_to(PATH, "laptop", &clone)
            .await
            .is(204, Some("in-step"))
    );
    assert_eq!(names(&server), ["a.md", "b.md"]);
    send(&server, 20, &[]).await;
    assert_eq!(names(&server), ["b.md"]);
}

#[tokio::test]
async fn status_counts_each_machine() {
    let server = TestServer::start().await;
    send(&server, 0, &[("a.md", b"one"), ("b.md", b"two")]).await;
    send(&server, 10, &[("a.md", b"one, now"), ("c.md", b"\xff")]).await;
    let large = server
        .post_to(PATH, "laptop", &sending(20, "too-large\n"))
        .await;
    assert!(large.is(204, Some("too-large")), "{large:?}");
    assert_eq!(
        names(&server),
        ["a.md"],
        "a folder too large changes nothing"
    );
    let outside = ["Root", "Dev-Root", "Origin-Url", "Branch"]
        .iter()
        .fold(event("session-end", "end-1", 30, 1), |f, n| {
            f.without(&format!("ME-Project-{n}"))
        });
    // The same end delivered again is one end; one in a project counts nowhere.
    for sent in [&outside, &outside, &event("session-end", "end-2", 31, 1)] {
        assert_eq!(server.post_event("laptop", sent).await.status, 204);
    }
    let known = memory_engine::read_memory_folders(&server.db()).unwrap();
    assert_eq!(known.keys().collect::<Vec<_>>(), ["laptop"]);
    let laptop = &known["laptop"];
    let folder = laptop.folders.values().next().unwrap();
    assert_eq!(laptop.folders.len(), 1);
    assert_eq!((folder.files, folder.refused), (1, 1));
    assert_eq!(folder.sent_at.to_utc_seconds(), at(20));
    assert_eq!((laptop.replaced, laptop.set_aside), (1, 1));
    assert_eq!((laptop.too_large, laptop.ends_without_project), (1, 1));
}

/// Nothing of the files is shown: the block of a start is byte for byte the one of a store that
/// holds the same texts in another project. Not the one of a store without them: how rare a word
/// is counts over the whole store, so any text stored anywhere can change the order of a block.
#[tokio::test]
async fn a_start_shows_nothing_of_the_files() {
    let (with, without) = (TestServer::start().await, TestServer::start().await);
    let machine = json!({ "machine": "laptop" });
    for server in [&with, &without] {
        for n in 0..8 {
            let text = format!("the kestrel nests on the reef, seen {n} times");
            let (kind, when) = (FactType::Semantic, common_time(n));
            server
                .seed_as(Some(PROJECT_HOME), &text, machine.clone(), kind, Some(when))
                .await;
        }
    }
    let files: Vec<(String, Vec<u8>)> = (0..40)
        .map(|n| {
            let text = format!("the kestrel nests on the reef, as file {n} says");
            (format!("reef-{n}.md"), text.into_bytes())
        })
        .collect();
    let files: Vec<(&str, &[u8])> = files
        .iter()
        .map(|(name, text)| (name.as_str(), text.as_slice()))
        .collect();
    send(&with, 0, &files).await;
    for (_, text) in &files {
        let (text, kind) = (std::str::from_utf8(text).unwrap(), FactType::Semantic);
        without
            .seed_as(
                Some("user:alice/project:other"),
                text,
                machine.clone(),
                kind,
                None,
            )
            .await;
    }
    with.wait_drained().await;
    for name in [
        "session-start-startup",
        "session-start-resume",
        "session-start-compact",
    ] {
        let start = fixture(name).header("ME-Event-Id", name);
        let (a, b) = (
            with.read_context("laptop", &start, None).await.raw,
            without.read_context("laptop", &start, None).await.raw,
        );
        assert!(a.contains("kestrel"), "{a}");
        assert_eq!(a, b, "{name}");
    }
}

fn common_time(n: i64) -> memory_engine::types::Timestamp {
    memory_engine::types::Timestamp::from_ymd_hms(2026, 11, 20, 9, 0, 0).unwrap()
        + memory_engine::types::Duration::minutes(n)
}
