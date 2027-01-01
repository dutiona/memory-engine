//! `POST /lifecycle/memory-files` (#1432): a project's memory folder on one machine, whole.
//!
//! The envelope, the project facts, the token and the answers are the event route's, with one header
//! more: `ME-Memory-Folder`, 1 to 64 lowercase hex digits that tell the folder from another of the
//! same project on that machine. The body is
//! `files <count>` and a line feed, then for each file its name (percent-encoded), its size in
//! bytes and its modification time, with single spaces and a line feed, then its bytes and a line
//! feed. A folder too large to send is the one line `too-large`.

use std::collections::BTreeSet;

use axum::extract::{Extension, Request, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use memory_engine::types::Timestamp;
use memory_engine::{MemoryFile, MemoryFolder};

use crate::auth::Machine;
use crate::home::Home;
use crate::lifecycle::{
    Admitted, Answer, admit, error_class, event_time, field, logged, status_of,
};
use crate::project::{Flaw, ProjectFacts, decode};
use crate::server::MemoryMcpServer;

/// Read a body; `None` when it is off its form, and then nothing of it is applied. The inner
/// `None` is a folder too large to send.
///
/// A name holds no `/` and is not `.` or `..`, and no name comes twice. One that no memory can hold,
/// not UTF-8 or with a control character, leaves the other files as they are: that file comes
/// without its bytes, under its name as sent, and is refused alone.
///
/// # Examples
///
/// ```
/// use memory_engine_mcp::memory_files::read_body;
///
/// let files = read_body(b"files 1\na%20b.md 3 2027-01-02T09:00:00Z\none\n").unwrap().unwrap();
/// assert_eq!((files[0].name.as_str(), files[0].bytes.as_deref()), ("a b.md", Some(&b"one"[..])));
/// assert!(read_body(b"files 0\n").unwrap().unwrap().is_empty());
/// assert!(read_body(b"too-large\n").unwrap().is_none());
/// assert!(read_body(b"files 2\na.md 3 2027-01-02T09:00:00Z\none\n").is_none(), "cut short");
/// ```
#[must_use]
pub fn read_body(body: &[u8]) -> Option<Option<Vec<MemoryFile>>> {
    if body == b"too-large\n" {
        return Some(None);
    }
    let (head, mut rest) = line(body)?;
    let count: usize = head.strip_prefix("files ").and_then(number)?;
    let (mut files, mut seen) = (Vec::new(), BTreeSet::new());
    for _ in 0..count {
        let (head, tail) = line(rest)?;
        let mut fields = head.split(' ');
        let (name, size, mtime) = (fields.next()?, fields.next()?, fields.next()?);
        // The encoding gives each name one form, so the names as sent tell two files apart.
        if !seen.insert(name) {
            return None;
        }
        let (name, kept) = match decode(name.as_bytes()) {
            Ok(name) => (name, true),
            Err(Flaw::NotUtf8 | Flaw::Control) => (name.to_owned(), false),
            Err(_) => return None,
        };
        let size = number(size)?;
        let bytes = tail.get(..size)?;
        rest = tail.get(size..)?.strip_prefix(b"\n")?;
        let named = !name.is_empty() && !name.contains('/') && name != "." && name != "..";
        if !named || fields.next().is_some() {
            return None;
        }
        files.push(MemoryFile {
            name,
            mtime: event_time(mtime)?,
            bytes: kept.then(|| bytes.to_vec()),
        });
    }
    rest.is_empty().then_some(Some(files))
}

/// The first line of `bytes`, without its line feed, and what follows it.
fn line(bytes: &[u8]) -> Option<(&str, &[u8])> {
    let end = bytes.iter().position(|&b| b == b'\n')?;
    Some((std::str::from_utf8(&bytes[..end]).ok()?, &bytes[end + 1..]))
}

/// A number in decimal digits alone: `usize` also parses a `+`.
fn number(text: &str) -> Option<usize> {
    text.bytes()
        .all(|b| b.is_ascii_digit())
        .then(|| text.parse().ok())?
}

/// The name of a folder: 1 to 64 lowercase hex digits.
fn is_folder(name: &str) -> bool {
    (1..=64).contains(&name.len()) && name.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

/// The route: [`admit`], then [`MemoryMcpServer::sync_memory_files`] in a task of its own, so a
/// client that hangs up never cancels the steps after the commit.
pub(crate) async fn memory_files(
    State(server): State<MemoryMcpServer>,
    Extension(machine): Extension<Machine>,
    request: Request,
) -> Response {
    let admitted = match admit(&server, &machine, request).await {
        Ok(admitted) => admitted,
        Err(refusal) => return *refusal,
    };
    tokio::spawn(async move { server.sync_memory_files(&machine, admitted).await })
        .await
        .unwrap_or_else(|_| {
            tracing::error!("a memory-files task panicked");
            Answer::status(StatusCode::UNPROCESSABLE_ENTITY)
        })
        .into_response()
}

impl MemoryMcpServer {
    /// Everything after the admission: 204 with `in-step` or `too-large`, 409 when a sending that read
    /// the folder later was applied before, 400 without a folder's name, 422 for a
    /// harness this route does not know, a session without a project or a body off its form, and
    /// 503 when the store cannot take the write now.
    async fn sync_memory_files(&self, machine: &Machine, admitted: Admitted) -> Answer {
        let Admitted {
            envelope,
            headers,
            body,
            fence: _fence,
        } = admitted;
        let facts = ProjectFacts::from_headers(&headers);
        let refuse = |why: &str| {
            tracing::warn!(
                machine = machine.as_str(),
                event_id = logged(&envelope.event_id),
                why,
                "memory files refused"
            );
            Answer::status(StatusCode::UNPROCESSABLE_ENTITY)
        };
        if envelope.harness != "claude-code" {
            return refuse("unknown harness");
        }
        let Some(key) = facts.key(machine) else {
            return refuse("no project");
        };
        let Some(files) = read_body(&body) else {
            return refuse("the body is off its form");
        };
        let Ok(name) = field(&headers, "ME-Memory-Folder", is_folder) else {
            return Answer::status(StatusCode::BAD_REQUEST);
        };
        let sent = files.is_some();
        let folder = MemoryFolder {
            machine: machine.as_str().to_owned(),
            folder: name.to_owned(),
            provenance: facts.provenance(Some(&key)),
            home: Home::Project(key).path(&self.user),
            harness: envelope.harness.clone(),
            client_version: envelope.client_version.clone(),
            sent_at: envelope.time,
            received_at: Timestamp::now(),
            files,
        };
        match self.engine.sync_memory_folder(folder, &[]).await {
            Ok(done) => {
                tracing::debug!(
                    machine = machine.as_str(),
                    stale = done.stale,
                    stored = done.stored,
                    replaced = done.replaced,
                    set_aside = done.set_aside,
                    moved = done.moved,
                    refused = done.refused,
                    "memory files"
                );
                if done.stale {
                    return Answer::status(StatusCode::CONFLICT);
                }
                Answer::done(if sent { "in-step" } else { "too-large" })
            }
            Err(error) => {
                tracing::warn!(
                    machine = machine.as_str(),
                    event_id = logged(&envelope.event_id),
                    class = error_class(&error),
                    "memory files failed"
                );
                Answer::status(status_of(&error))
            }
        }
    }
}
