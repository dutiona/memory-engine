//! JSONL session log parser for Claude Code session files.
//!
//! Provides types and functions for deserializing raw JSONL lines into
//! [`SessionEntry`] values and extracting structured content blocks.

use std::io::{BufRead, Read};

use crate::types::Timestamp;
use serde::Deserialize;

// ---------------------------------------------------------------------------
// Types
// ---------------------------------------------------------------------------

/// The `type` discriminant at the JSONL line level.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum EntryType {
    Assistant,
    User,
    Progress,
    QueueOperation,
    FileHistorySnapshot,
    LastPrompt,
    #[serde(other)]
    Unknown,
}

/// A single line from a Claude Code JSONL session file.
///
/// Several fields (`cwd`, `git_branch`, `data`) mirror the on-disk JSONL schema
/// for round-trip fidelity but are not consumed by the current pipeline; they
/// are retained as deserialization targets and documentation of the wire
/// format. The `#[allow(dead_code)]` is scoped to those fields and surfaced
/// only because the module is `pub(crate)`.
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionEntry {
    #[serde(rename = "type")]
    pub entry_type: EntryType,
    pub session_id: Option<String>,
    pub timestamp: Option<String>,
    pub uuid: Option<String>,
    pub parent_uuid: Option<String>,
    #[allow(dead_code)] // schema field, parsed but not yet consumed
    pub cwd: Option<String>,
    #[allow(dead_code)] // schema field, parsed but not yet consumed
    pub git_branch: Option<String>,
    #[serde(default)]
    pub message: Option<MessagePayload>,
    #[serde(default, deserialize_with = "tool_use_result")]
    pub tool_use_result: Option<ToolUseResult>,
    #[serde(default)]
    pub is_meta: Option<serde_json::Value>,
    #[serde(default)]
    pub is_compact_summary: Option<serde_json::Value>,
    /// Set on the row Claude Code writes for a failed API call: its text is Claude Code's, not
    /// the model's (raw, so a wrong-typed value never fails the line).
    #[serde(default)]
    pub is_api_error_message: Option<serde_json::Value>,
    #[serde(default)]
    #[allow(dead_code)] // schema field, parsed but not yet consumed
    pub data: Option<serde_json::Value>,
}

/// Message payload attached to user/assistant entries.
#[derive(Debug, Clone, Deserialize)]
pub struct MessagePayload {
    #[allow(dead_code)] // schema field; role is inferred from `EntryType` instead
    pub role: Option<String>,
    pub content: Option<serde_json::Value>,
    /// The model that wrote the message; `<synthetic>` marks one Claude Code wrote itself (raw,
    /// so a wrong-typed value never fails the line).
    #[serde(default)]
    pub model: Option<serde_json::Value>,
}

/// The prefix Claude Code writes when the user interrupts a turn; both
/// transcript readers use it.
pub const INTERRUPTED: &str = "[Request interrupted by user";

/// Whether a tool result records a user interrupt (#1154).
///
/// An object records one when its `interrupted` is `true`, a text when it opens with
/// [`INTERRUPTED`]: a string, or an array whose first `text` block (with a string `text`) does.
/// A call is interrupted when its `toolUseResult` or its `tool_result` block's `content` records
/// one: both transcript readers apply this one rule.
///
/// # Examples
///
/// ```
/// use memory_engine::bootstrap::records_an_interrupt;
/// use serde_json::json;
///
/// assert!(records_an_interrupt(&json!({ "stdout": "", "interrupted": true })));
/// assert!(records_an_interrupt(&json!("[Request interrupted by user for tool use]")));
/// assert!(records_an_interrupt(&json!([{ "type": "text", "text": "[Request interrupted by user]" }])));
/// // An object's text is never read, and the marker must open the text.
/// assert!(!records_an_interrupt(&json!({ "stdout": "[Request interrupted by user" })));
/// assert!(!records_an_interrupt(&json!("Error: [Request interrupted by user for tool use]")));
/// ```
#[must_use]
pub fn records_an_interrupt(value: &serde_json::Value) -> bool {
    use serde_json::Value;
    match value {
        Value::Object(map) => map.get("interrupted") == Some(&Value::Bool(true)),
        Value::String(text) => text.starts_with(INTERRUPTED),
        Value::Array(blocks) => blocks
            .iter()
            .filter(|b| b.get("type").and_then(Value::as_str) == Some("text"))
            .find_map(|b| b.get("text").and_then(Value::as_str))
            .is_some_and(|text| text.starts_with(INTERRUPTED)),
        _ => false,
    }
}

/// Result of a tool invocation, carried on user-type entries.
///
/// Not `Deserialize`-derived: the wire field is a `toolUseResult` of any JSON
/// shape (a string, an array, a number, an object), so the field carries its
/// own `deserialize_with` (see [`tool_use_result`]).
#[derive(Debug, Clone, Default)]
pub struct ToolUseResult {
    pub stdout: Option<String>,
    pub stderr: Option<String>,
    /// Whether the result records an interrupt ([`records_an_interrupt`]).
    pub interrupted: bool,
    pub is_error: Option<bool>,
}

/// Deserialize a `toolUseResult` of any JSON shape into an `Option<ToolUseResult>`.
///
/// Every non-null value is `Some`: a `None` would make a result row that carries
/// no `tool_result` block a prompt. An object keeps
/// its fields when they are typed (a string `stdout`/`stderr`, a bool `isError`;
/// `interrupted` is [`records_an_interrupt`] of the whole value); a wrong-typed
/// field is dropped, never an error. A string becomes `stdout`; any other value
/// (array, number, bool) is the default. An array is not put in `stdout` on
/// purpose: `outcome.rs` `has_short_sha` would read an MCP call ID in it as a
/// commit.
fn tool_use_result<'de, D: serde::Deserializer<'de>>(
    d: D,
) -> Result<Option<ToolUseResult>, D::Error> {
    let value = serde_json::Value::deserialize(d)?;
    let interrupted = records_an_interrupt(&value);
    Ok(match value {
        serde_json::Value::Null => None,
        serde_json::Value::Object(map) => Some(ToolUseResult {
            stdout: map
                .get("stdout")
                .and_then(serde_json::Value::as_str)
                .map(String::from),
            stderr: map
                .get("stderr")
                .and_then(serde_json::Value::as_str)
                .map(String::from),
            interrupted,
            is_error: map.get("isError").and_then(serde_json::Value::as_bool),
        }),
        serde_json::Value::String(s) => Some(ToolUseResult {
            stdout: Some(s),
            interrupted,
            ..Default::default()
        }),
        _ => Some(ToolUseResult {
            interrupted,
            ..Default::default()
        }),
    })
}

/// Parsed content block from `message.content` array.
#[derive(Debug, Clone)]
pub enum ContentBlock {
    Text(String),
    ToolUse {
        /// The block's `id`, which the `tool_result` answering it names (#1159).
        id: Option<String>,
        name: String,
        input: serde_json::Value,
    },
    ToolResult {
        // Captured from the wire but not yet inspected by the filter, which
        // only needs to know a tool-result block is present.
        #[allow(dead_code)]
        content: String,
        #[allow(dead_code)]
        is_error: bool,
    },
    /// Any other block, `thinking` included: the bootstrap never reads a model's reasoning.
    Other,
}

// ---------------------------------------------------------------------------
// Functions
// ---------------------------------------------------------------------------

/// Maximum bytes buffered for a single JSONL line.
///
/// `BufRead::lines()` grows one `String` per line with no ceiling, so a hostile
/// (or corrupt) file containing a single newline-free run would force an
/// allocation proportional to its size — an unbounded-memory `DoS` on otherwise
/// best-effort parsing. Any logical line longer than this cap is drained and
/// skipped as malformed rather than buffered (see [`parse_session_file`]).
///
/// 8 MiB is generously above any legitimate Claude Code session line (whole
/// tool outputs and message payloads sit well under it) while bounding the
/// worst-case working set to a constant.
pub const MAX_JSONL_LINE_BYTES: usize = 8 * 1024 * 1024;

/// Default ceiling on total bytes read from one session stream (#293).
///
/// The per-line cap ([`MAX_JSONL_LINE_BYTES`]) bounds a single allocation, but a
/// hostile file of *many* in-bounds lines still streams unboundedly. This caps
/// the whole stream: the reader is wrapped in `Read::take`, so reading stops
/// after this many bytes regardless of line structure. Any logical line
/// straddling the boundary is truncated and, lacking its terminating newline,
/// is treated as a (final) malformed/oversized line rather than parsed.
///
/// 256 MiB is generously above any real Claude Code session file while keeping
/// the worst-case I/O bounded. It is [`crate::BACKFILL_BODY_BYTES`], the backfill
/// route's body limit for every kind but a transcript. Surfaced as
/// [`crate::bootstrap::BootstrapConfig::max_session_bytes`].
pub const DEFAULT_MAX_SESSION_BYTES: u64 = crate::limits::BACKFILL_BODY_BYTES as u64;

/// Default ceiling on the number of [`SessionEntry`] values retained from one
/// stream (#293).
///
/// Each parsed entry is pushed into an in-memory `Vec`, and every downstream
/// pass (turn reconstruction, classification, extraction) is at least linear in
/// the entry count — so an unbounded count is both a memory and a CPU `DoS`.
/// Once this many entries are collected the parse loop stops with a `warn`,
/// analogous to the oversized-line skip. The session is processed best-effort on
/// the retained prefix.
///
/// 1,000,000 entries is far beyond any genuine session while bounding the
/// working set to a constant. Surfaced as
/// [`crate::bootstrap::BootstrapConfig::max_entries`].
pub const DEFAULT_MAX_ENTRIES: usize = 1_000_000;

/// Outcome of reading one logical line under a byte cap.
enum BoundedLine {
    /// A complete line within the cap, trailing `\n` stripped.
    Line(Vec<u8>),
    /// The line exceeded the cap; its bytes were drained to the next newline
    /// (or EOF) and discarded. Counts as malformed.
    Oversized,
    /// End of input.
    Eof,
}

/// Read one logical line, buffering at most `cap` bytes.
///
/// On an oversized line the excess is drained via `fill_buf`/`consume` so memory
/// stays flat and the *next* read resynchronizes at the following newline,
/// rather than emitting a cascade of fragment "lines".
fn read_bounded_line(
    reader: &mut impl std::io::BufRead,
    cap: usize,
) -> std::io::Result<BoundedLine> {
    let mut buf = Vec::new();
    // Read at most cap+1 bytes or until a newline, whichever comes first.
    // `saturating_add` guards the (unreachable for our 8 MiB cap) usize::MAX case.
    let n = reader
        .by_ref()
        .take((cap as u64).saturating_add(1))
        .read_until(b'\n', &mut buf)?;
    if n == 0 {
        return Ok(BoundedLine::Eof);
    }
    // Only `\n` is stripped here; a trailing `\r` (CRLF) is left in `buf` and
    // removed downstream by `line.trim()` before JSON parsing.
    if buf.last() == Some(&b'\n') {
        buf.pop();
        return Ok(BoundedLine::Line(buf));
    }
    // No newline seen. Either a final unterminated line within the cap, or a
    // line longer than the cap (we stopped one byte past it).
    if buf.len() <= cap {
        return Ok(BoundedLine::Line(buf));
    }
    // Oversized: drain the remainder of this line, discarding in place.
    loop {
        let chunk = reader.fill_buf()?;
        if chunk.is_empty() {
            break; // EOF mid-line
        }
        if let Some(pos) = chunk.iter().position(|&b| b == b'\n') {
            reader.consume(pos + 1); // consume through the newline
            break;
        }
        let len = chunk.len();
        reader.consume(len);
    }
    Ok(BoundedLine::Oversized)
}

/// Parse a JSONL file into a sequence of [`SessionEntry`] values, under three
/// independent resource bounds against hostile or corrupt input (#293):
///
/// 1. **Per-line** ([`MAX_JSONL_LINE_BYTES`]): a single newline-free run cannot
///    force an allocation proportional to its size.
/// 2. **Per-stream** (`max_session_bytes`): the reader is wrapped in
///    [`std::io::Read::take`], so total bytes read are capped even for a file of
///    many in-bounds lines. A line straddling the boundary loses its newline and
///    is counted as a (final) oversized line. `0` = no per-stream limit.
/// 3. **Per-entry-count** (`max_entries`): parsing stops once this many entries
///    are retained, so the in-memory `Vec` — and every downstream linear pass —
///    stays bounded. `0` = no entry-count limit.
///
/// Both `0`-sentinels follow the `max_turns` convention (`0` = unbounded); the
/// real defaults live in [`DEFAULT_MAX_SESSION_BYTES`] / [`DEFAULT_MAX_ENTRIES`].
///
/// Malformed lines are skipped with a `tracing::warn`; this function never
/// fails so callers always get a best-effort result.
///
/// Returns `(entries, malformed_count)` where `malformed_count` is the number
/// of non-empty lines that failed to parse (including oversized ones).
pub fn parse_session_file(
    reader: impl std::io::BufRead,
    max_session_bytes: u64,
    max_entries: usize,
) -> (Vec<SessionEntry>, usize) {
    parse_session_file_capped(
        stream(reader, max_session_bytes),
        MAX_JSONL_LINE_BYTES,
        max_entries,
    )
}

/// [`parse_session_file`] with explicit per-line and per-entry caps (test seam).
fn parse_session_file_capped(
    reader: impl std::io::BufRead,
    cap: usize,
    max_entries: usize,
) -> (Vec<SessionEntry>, usize) {
    let mut entries = Vec::new();
    let (_, malformed, _) = read_lines(reader, cap, max_entries, |line_no, line| {
        let entry = serde_json::from_str(line)
            .map_err(
                |e| tracing::warn!(line = line_no, error = %e, "skipping malformed JSONL line"),
            )
            .ok()?;
        entries.push(entry);
        Some(())
    });
    (entries, malformed)
}

/// The JSON objects of a JSON Lines stream, under the bounds of ADR-0009's session importer.
///
/// The bounds are 8 MiB per line, `max_bytes` for the stream and `max_lines` objects kept, `0`
/// meaning no limit for either. Each object comes with its 1-based line
/// number, counted over every line, empty ones included.
///
/// Returns the objects, how many non-empty lines were skipped (oversized, not UTF-8, not JSON,
/// or JSON that is not an object), and whether it stopped at `max_lines` with a non-empty line
/// left unread, so a caller can refuse a stream rather than take its first `max_lines` objects.
/// A skipped line is never logged with its bytes.
///
/// # Examples
///
/// ```
/// use memory_engine::bootstrap::read_json_lines;
///
/// let (objects, malformed, truncated) = read_json_lines(&b"{\"a\":1}\n\n[2]\n{\"b\":3}\n"[..], 0, 0);
/// assert_eq!(objects.iter().map(|(line, _)| *line).collect::<Vec<_>>(), [1, 4]);
/// assert_eq!((malformed, truncated), (1, false));
/// assert!(read_json_lines(&b"{}\n{}\n"[..], 0, 1).2, "a line is left unread");
/// ```
#[must_use]
pub fn read_json_lines(
    reader: impl std::io::BufRead,
    max_bytes: u64,
    max_lines: usize,
) -> (Vec<(usize, serde_json::Value)>, usize, bool) {
    read_json_lines_capped(stream(reader, max_bytes), MAX_JSONL_LINE_BYTES, max_lines)
}

/// [`read_json_lines`] with an explicit per-line cap (test seam).
fn read_json_lines_capped(
    reader: impl std::io::BufRead,
    cap: usize,
    max_lines: usize,
) -> (Vec<(usize, serde_json::Value)>, usize, bool) {
    let mut objects = Vec::new();
    let (_, malformed, truncated) =
        each_json_line_capped(reader, cap, max_lines, |line, object| {
            objects.push((line, serde_json::Value::Object(object)));
        });
    (objects, malformed, truncated)
}

/// [`read_json_lines`], handing each object and its line number to `each` instead of keeping it,
/// so a stream is read in the memory of its longest line (#1189).
///
/// Returns how many objects there were, how many non-empty lines were skipped, and whether it
/// stopped at `max_lines` with a non-empty line left unread. The objects before that line have
/// been handed over by then.
///
/// # Examples
///
/// ```
/// use memory_engine::bootstrap::each_json_line;
///
/// let mut lines = Vec::new();
/// let counts = each_json_line(&b"{\"a\":1}\n\n[2]\n{\"b\":3}\n"[..], 0, 0, |line, _| lines.push(line));
/// assert_eq!((lines, counts), (vec![1, 4], (2, 1, false)));
/// ```
pub fn each_json_line(
    reader: impl std::io::BufRead,
    max_bytes: u64,
    max_lines: usize,
    each: impl FnMut(usize, serde_json::Map<String, serde_json::Value>),
) -> (usize, usize, bool) {
    let reader = stream(reader, max_bytes);
    each_json_line_capped(reader, MAX_JSONL_LINE_BYTES, max_lines, each)
}

fn each_json_line_capped(
    mut reader: impl std::io::BufRead,
    cap: usize,
    max_lines: usize,
    mut each: impl FnMut(usize, serde_json::Map<String, serde_json::Value>),
) -> (usize, usize, bool) {
    let (objects, malformed, at_cap) = read_lines(&mut reader, cap, max_lines, |line_no, line| {
        let object = serde_json::from_str(line).ok()?;
        each(line_no, object);
        Some(())
    });
    let truncated = at_cap && holds_a_line(&mut reader, cap);
    (objects, malformed, truncated)
}

/// Whether `reader` still holds a non-empty line; a read that fails cannot tell, so it counts as
/// one.
fn holds_a_line(reader: &mut impl std::io::BufRead, cap: usize) -> bool {
    loop {
        match read_bounded_line(reader, cap) {
            Ok(BoundedLine::Eof) => return false,
            Ok(BoundedLine::Line(bytes)) if bytes.trim_ascii().is_empty() => {}
            Ok(BoundedLine::Line(_) | BoundedLine::Oversized) | Err(_) => return true,
        }
    }
}

/// `reader` under the per-stream byte ceiling: `Read::take`, re-buffered because the `Take`
/// adapter is `Read`, not `BufRead`, and the line reader needs the latter
/// (`read_until`/`fill_buf`/`consume`). `0` is the "no per-stream limit" sentinel (matching
/// the `max_turns` convention), mapped to the maximum so `Read::take` does not read *nothing*.
fn stream(reader: impl std::io::BufRead, max_bytes: u64) -> impl std::io::BufRead {
    let cap = if max_bytes == 0 { u64::MAX } else { max_bytes };
    std::io::BufReader::new(reader.take(cap))
}

/// The bounded line loop both importers share: each non-empty line within `cap` bytes, as
/// UTF-8 and trimmed, goes to `take` with its line number; `None` counts it malformed, as
/// does an oversized or non-UTF-8 line. It stops after `max` taken lines (`0` = no limit), and
/// answers how many were taken, how many were malformed, and whether it stopped there.
fn read_lines(
    mut reader: impl std::io::BufRead,
    cap: usize,
    max: usize,
    mut take: impl FnMut(usize, &str) -> Option<()>,
) -> (usize, usize, bool) {
    let mut kept = 0;
    let mut malformed = 0;
    let mut line_no = 0usize;
    loop {
        if max > 0 && kept >= max {
            tracing::warn!(
                max_entries = max,
                "truncating session: reached entry-count cap (remaining lines discarded)"
            );
            return (kept, malformed, true);
        }
        match read_bounded_line(&mut reader, cap) {
            Ok(BoundedLine::Eof) => break,
            Ok(BoundedLine::Oversized) => {
                line_no += 1;
                tracing::warn!(
                    line = line_no,
                    cap,
                    "skipping oversized JSONL line (exceeds per-line byte cap)"
                );
                malformed += 1;
            }
            Ok(BoundedLine::Line(bytes)) => {
                line_no += 1;
                let line = match std::str::from_utf8(&bytes) {
                    Ok(s) => s,
                    Err(e) => {
                        tracing::warn!(line = line_no, error = %e, "skipping non-UTF8 JSONL line");
                        malformed += 1;
                        continue;
                    }
                };
                let trimmed = line.trim();
                if trimmed.is_empty() {
                    continue;
                }
                match take(line_no, trimmed) {
                    Some(()) => kept += 1,
                    None => malformed += 1,
                }
            }
            Err(e) => {
                // A read error is typically persistent (bad descriptor); stop to
                // avoid a busy loop and return the best-effort result so far.
                tracing::warn!(line = line_no + 1, error = %e, "failed to read line; stopping");
                malformed += 1;
                break;
            }
        }
    }
    (kept, malformed, false)
}

/// Parse the content blocks from a [`MessagePayload`]'s `content` field.
///
/// A string is one text block; any other non-array none.
pub fn parse_content_blocks(content: &serde_json::Value) -> Vec<ContentBlock> {
    if let Some(arr) = content.as_array() {
        return arr.iter().map(parse_single_block).collect();
    }
    if let Some(s) = content.as_str() {
        return vec![ContentBlock::Text(s.to_owned())];
    }
    Vec::new()
}

fn parse_single_block(obj: &serde_json::Value) -> ContentBlock {
    let block_type = obj
        .get("type")
        .and_then(serde_json::Value::as_str)
        .unwrap_or("");

    match block_type {
        "text" => {
            let text = obj
                .get("text")
                .and_then(serde_json::Value::as_str)
                .unwrap_or("")
                .to_owned();
            ContentBlock::Text(text)
        }
        "tool_use" => {
            let name = obj
                .get("name")
                .and_then(serde_json::Value::as_str)
                .unwrap_or("")
                .to_owned();
            let input = obj.get("input").cloned().unwrap_or(serde_json::Value::Null);
            let id = obj
                .get("id")
                .and_then(serde_json::Value::as_str)
                .map(str::to_owned);
            ContentBlock::ToolUse { id, name, input }
        }
        "tool_result" => {
            let content = match obj.get("content") {
                Some(v) if v.is_string() => v.as_str().unwrap_or("").to_owned(),
                Some(v) => v.to_string(),
                None => String::new(),
            };
            let is_error = obj
                .get("is_error")
                .and_then(serde_json::Value::as_bool)
                .unwrap_or(false);
            ContentBlock::ToolResult { content, is_error }
        }
        _ => ContentBlock::Other,
    }
}

/// Parse a timestamp string to `Timestamp`, returning `None` on failure.
///
/// Tries RFC 3339 first, then falls back to `%Y-%m-%dT%H:%M:%S` (no timezone).
///
/// # Examples
///
/// ```
/// use memory_engine::bootstrap::parse_timestamp;
///
/// let ms = parse_timestamp("2026-03-19T10:00:00.120Z").unwrap();
/// assert_eq!(ms.timestamp_subsec_millis(), 120);
/// assert_eq!(parse_timestamp("2026-03-19T10:00:00"), parse_timestamp("2026-03-19T10:00:00Z"));
/// assert_eq!(parse_timestamp("yesterday"), None);
/// ```
#[must_use]
pub fn parse_timestamp(s: &str) -> Option<Timestamp> {
    Timestamp::parse_rfc3339(s)
        .or_else(|_| Timestamp::parse_naive_utc(s))
        .ok()
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {

    use super::*;
    use std::io::BufReader;

    /// Parse with no per-stream/per-entry caps (per-line cap still applies).
    /// Keeps the line-level tests focused on their own concern.
    fn parse_all(reader: impl std::io::BufRead) -> (Vec<SessionEntry>, usize) {
        parse_session_file(reader, 0, 0)
    }

    /// Parse with an explicit per-line cap and no entry-count cap.
    fn parse_capped(reader: impl std::io::BufRead, cap: usize) -> (Vec<SessionEntry>, usize) {
        parse_session_file_capped(reader, cap, 0)
    }

    #[test]
    fn parse_empty_file() {
        let reader = BufReader::new(b"" as &[u8]);
        let (entries, _malformed) = parse_all(reader);
        assert!(entries.is_empty());
    }

    #[test]
    fn parse_skips_oversized_line_and_resyncs() {
        // A line longer than the cap is drained and skipped; the *next* line
        // must still parse (proving the drain resynchronized at the newline
        // rather than emitting a cascade of fragment lines).
        let big = "x".repeat(200); // no embedded newline, far over the cap
        let input = format!("{big}\n{{\"type\":\"user\"}}\n");
        let (entries, malformed) = parse_capped(input.as_bytes(), 64);
        assert_eq!(
            entries.len(),
            1,
            "valid line after oversized must still parse"
        );
        assert_eq!(entries[0].entry_type, EntryType::User);
        assert_eq!(malformed, 1, "the oversized line counts once as malformed");
    }

    #[test]
    fn parse_line_at_cap_boundary_parses() {
        // A valid line whose length is exactly the cap must parse normally —
        // the cap is inclusive of legitimate lines, exclusive of overflow.
        let line = r#"{"type":"user"}"#;
        assert_eq!(line.len(), 15);
        let (entries, malformed) = parse_capped(line.as_bytes(), 15);
        assert_eq!(entries.len(), 1);
        assert_eq!(malformed, 0);
    }

    #[test]
    fn parse_oversized_unterminated_at_eof() {
        // An oversized final line with no trailing newline drains to EOF and is
        // counted once; the parser terminates rather than looping.
        let big = "y".repeat(100);
        let (entries, malformed) = parse_capped(big.as_bytes(), 16);
        assert!(entries.is_empty());
        assert_eq!(malformed, 1);
    }

    #[test]
    fn parse_truncates_at_entry_count_cap() {
        // #293 residual: a flood of small, individually-valid lines must not grow
        // the entry Vec without bound. With max_entries=3, only the first 3 of
        // 10 valid lines are retained; the rest are discarded (not parsed), so
        // downstream linear passes stay bounded.
        let mut input = String::new();
        for _ in 0..10 {
            input.push_str("{\"type\":\"user\"}\n");
        }
        let (entries, malformed) =
            parse_session_file_capped(input.as_bytes(), MAX_JSONL_LINE_BYTES, 3);
        assert_eq!(
            entries.len(),
            3,
            "entry count must be capped at max_entries"
        );
        assert_eq!(
            malformed, 0,
            "truncated-away lines are discarded, not counted as malformed"
        );
    }

    #[test]
    fn parse_entry_count_cap_zero_is_unbounded() {
        // max_entries == 0 disables the entry-count cap: all valid lines parse.
        let mut input = String::new();
        for _ in 0..10 {
            input.push_str("{\"type\":\"user\"}\n");
        }
        let (entries, _malformed) =
            parse_session_file_capped(input.as_bytes(), MAX_JSONL_LINE_BYTES, 0);
        assert_eq!(entries.len(), 10);
    }

    #[test]
    fn parse_truncates_at_session_byte_cap() {
        // #293 residual: the per-stream byte ceiling (via Read::take) stops the
        // reader mid-file. Three 15-byte lines + newlines = 48 bytes total; a
        // 31-byte cap admits the first two whole lines (32 bytes would include
        // the 2nd newline, but at 31 we stop one byte short, leaving the 2nd
        // line unterminated → counted as a final oversized/malformed line).
        let line = "{\"type\":\"user\"}"; // 15 bytes
        assert_eq!(line.len(), 15);
        let input = format!("{line}\n{line}\n{line}\n");
        // Admit exactly the first full line + newline (16 bytes), then 15 bytes
        // of the second line with no terminating newline.
        let (entries, _malformed) = parse_session_file(input.as_bytes(), 31, 0);
        assert_eq!(
            entries.len(),
            2,
            "per-stream cap admits the first whole line plus the unterminated second"
        );
    }

    #[test]
    fn parse_session_byte_cap_zero_is_unbounded() {
        // max_session_bytes == 0 is the "no per-stream limit" sentinel (matching
        // the max_turns convention) — it must NOT be passed verbatim to
        // Read::take, which would read nothing. All valid lines must parse.
        let mut input = String::new();
        for _ in 0..5 {
            input.push_str("{\"type\":\"user\"}\n");
        }
        let (entries, _malformed) = parse_session_file(input.as_bytes(), 0, 0);
        assert_eq!(
            entries.len(),
            5,
            "the 0 sentinel must mean unbounded, not take(0)/read-nothing"
        );
    }

    /// The backfill route's reader keeps the importer's bounds: an oversized line is skipped,
    /// counted and resynchronized; the stream and object caps hold; a line that is not UTF-8,
    /// not JSON or not an object is counted; line numbers count every line, empty ones included.
    #[test]
    fn read_json_lines_keeps_the_importer_bounds() {
        let big = "x".repeat(200);
        let input = format!("{{\"a\":1}}\n\n{big}\n{{\"b\":2}}\n[1]\nnot json\n\"text\"\n");
        let mut bytes = input.into_bytes();
        bytes.extend_from_slice(b"\xff\xfe\n{\"c\":3}\n");

        let (objects, malformed, truncated) = read_json_lines_capped(bytes.as_slice(), 64, 0);
        let lines: Vec<usize> = objects.iter().map(|(n, _)| *n).collect();
        assert_eq!(lines, [1, 4, 9], "line numbers over all lines");
        assert_eq!(objects[1].1, serde_json::json!({ "b": 2 }));
        assert_eq!(
            malformed, 5,
            "oversized, an array, not JSON, a string, not UTF-8"
        );
        assert!(!truncated);

        let (objects, _, truncated) = read_json_lines_capped(bytes.as_slice(), 64, 2);
        assert_eq!(objects.len(), 2, "the object cap");
        assert!(truncated, "lines are left unread: the caller is told");

        let line = "{\"type\":\"user\"}";
        let stream = format!("{line}\n{line}\n{line}\n");
        let (objects, _, _) = read_json_lines(stream.as_bytes(), 31, 0);
        assert_eq!(objects.len(), 2, "the stream cap");
        let (objects, malformed, truncated) = read_json_lines(stream.as_bytes(), 0, 0);
        assert_eq!(
            (objects.len(), malformed, truncated),
            (3, 0, false),
            "0 is no limit"
        );
        let (objects, _, truncated) = read_json_lines(format!("{stream}\n\n").as_bytes(), 0, 3);
        assert_eq!(
            (objects.len(), truncated),
            (3, false),
            "the cap reached with only empty lines left"
        );
    }

    #[test]
    fn parse_malformed_line_skipped() {
        let input = r#"not valid json
{"type":"user","sessionId":"a1b2c3"}
"#;
        let reader = BufReader::new(input.as_bytes());
        let (entries, malformed) = parse_all(reader);
        assert_eq!(entries.len(), 1);
        assert_eq!(malformed, 1, "one malformed line should be counted");
        assert_eq!(entries[0].entry_type, EntryType::User);
    }

    #[test]
    fn parse_user_message() {
        let line = r#"{"type":"user","sessionId":"sess-001","timestamp":"2026-03-19T10:00:00Z","uuid":"u1","parentUuid":null,"cwd":"/tmp","message":{"role":"user","content":[{"type":"text","text":"hello world"}]}}"#;
        let reader = BufReader::new(line.as_bytes());
        let (entries, _malformed) = parse_all(reader);
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].entry_type, EntryType::User);
        let msg = entries[0].message.as_ref().unwrap();
        assert_eq!(msg.role.as_deref(), Some("user"));
    }

    #[test]
    fn parse_assistant_tool_use() {
        let line = r#"{"type":"assistant","sessionId":"sess-001","timestamp":"2026-03-19T10:01:00Z","uuid":"u2","parentUuid":"u1","message":{"role":"assistant","content":[{"type":"tool_use","name":"Bash","input":{"command":"cargo test"}}]}}"#;
        let reader = BufReader::new(line.as_bytes());
        let (entries, _malformed) = parse_all(reader);
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].entry_type, EntryType::Assistant);
        let content = entries[0]
            .message
            .as_ref()
            .unwrap()
            .content
            .as_ref()
            .unwrap();
        let blocks = parse_content_blocks(content);
        assert_eq!(blocks.len(), 1);
        assert!(matches!(&blocks[0], ContentBlock::ToolUse { name, .. } if name == "Bash"));
    }

    #[test]
    fn parse_tool_result_entry() {
        let line = r#"{"type":"user","sessionId":"sess-001","uuid":"u3","parentUuid":"u2","toolUseResult":{"stdout":"ok","stderr":"","isError":false}}"#;
        let reader = BufReader::new(line.as_bytes());
        let (entries, _malformed) = parse_all(reader);
        assert_eq!(entries.len(), 1);
        let result = entries[0].tool_use_result.as_ref().unwrap();
        assert_eq!(result.stdout.as_deref(), Some("ok"));
        assert_eq!(result.is_error, Some(false));
    }

    #[test]
    fn parse_progress_entry() {
        let line = r#"{"type":"progress","sessionId":"sess-001","data":{"status":"running"}}"#;
        let reader = BufReader::new(line.as_bytes());
        let (entries, _malformed) = parse_all(reader);
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].entry_type, EntryType::Progress);
    }

    #[test]
    fn parse_content_blocks_text() {
        let content = serde_json::json!([{"type": "text", "text": "hello"}]);
        let blocks = parse_content_blocks(&content);
        assert_eq!(blocks.len(), 1);
        assert!(matches!(&blocks[0], ContentBlock::Text(t) if t == "hello"));
    }

    #[test]
    fn parse_content_blocks_tool_use() {
        let content =
            serde_json::json!([{"type": "tool_use", "name": "Read", "input": {"path": "/tmp"}}]);
        let blocks = parse_content_blocks(&content);
        assert_eq!(blocks.len(), 1);
        match &blocks[0] {
            ContentBlock::ToolUse { name, input, .. } => {
                assert_eq!(name, "Read");
                assert_eq!(input["path"], "/tmp");
            }
            other => panic!("expected ToolUse, got {other:?}"),
        }
    }

    #[test]
    fn parse_content_blocks_skip_thinking() {
        let content =
            serde_json::json!([{"type": "thinking", "thinking": "let me reason about this"}]);
        let blocks = parse_content_blocks(&content);
        assert_eq!(blocks.len(), 1);
        assert!(matches!(&blocks[0], ContentBlock::Other));
    }

    #[test]
    fn parse_timestamp_valid() {
        let dt = parse_timestamp("2026-03-19T10:30:00Z").unwrap();
        assert_eq!(dt.to_utc_seconds(), "2026-03-19T10:30:00Z");
    }

    #[test]
    fn parse_timestamp_invalid() {
        assert!(parse_timestamp("not-a-date").is_none());
    }

    #[test]
    fn parse_timestamp_naive_no_timezone_fallback() {
        // No timezone suffix: RFC 3339 parse fails, the naive fallback
        // in `parse_timestamp` takes over and interprets it as UTC.
        let dt = parse_timestamp("2026-03-19T10:30:45").unwrap();
        assert_eq!(dt.to_utc_seconds(), "2026-03-19T10:30:45Z");
        // The naive timestamp must be promoted to the UTC zone.
        assert_eq!(dt, parse_timestamp("2026-03-19T10:30:45Z").unwrap());
    }

    #[test]
    fn parse_content_blocks_tool_result_string_content() {
        // String content + is_error=true exercises the `v.is_string()` arm
        // of `parse_single_block`'s `tool_result` case and its explicit is_error read.
        let content = serde_json::json!([{
            "type": "tool_result",
            "content": "command output",
            "is_error": true
        }]);
        let blocks = parse_content_blocks(&content);
        assert_eq!(blocks.len(), 1);
        match &blocks[0] {
            ContentBlock::ToolResult { content, is_error } => {
                assert_eq!(content, "command output");
                assert!(*is_error);
            }
            other => panic!("expected ToolResult, got {other:?}"),
        }
    }

    #[test]
    fn parse_content_blocks_tool_result_non_string_content_defaults_no_error() {
        // Non-string content takes the `Some(v) => v.to_string()` arm, and
        // a missing `is_error` defaults to false.
        let content = serde_json::json!([{
            "type": "tool_result",
            "content": [{"type": "text", "text": "nested"}]
        }]);
        let blocks = parse_content_blocks(&content);
        assert_eq!(blocks.len(), 1);
        match &blocks[0] {
            ContentBlock::ToolResult { content, is_error } => {
                // Serialized JSON of the non-string content.
                assert!(content.contains("nested"));
                assert!(!*is_error, "missing is_error must default to false");
            }
            other => panic!("expected ToolResult, got {other:?}"),
        }
    }

    #[test]
    fn parse_content_blocks_tool_result_missing_content_empty_string() {
        // Absent `content` takes the `None => String::new()` arm.
        let content = serde_json::json!([{"type": "tool_result"}]);
        let blocks = parse_content_blocks(&content);
        assert_eq!(blocks.len(), 1);
        match &blocks[0] {
            ContentBlock::ToolResult { content, is_error } => {
                assert_eq!(content, "");
                assert!(!*is_error);
            }
            other => panic!("expected ToolResult, got {other:?}"),
        }
    }

    #[test]
    fn parse_content_blocks_reads_a_string_as_one_text_block() {
        let blocks = parse_content_blocks(&serde_json::json!("hello"));
        assert_eq!(blocks.len(), 1);
        assert!(matches!(&blocks[0], ContentBlock::Text(t) if t == "hello"));
        assert!(parse_content_blocks(&serde_json::json!(7)).is_empty());
    }

    #[test]
    fn a_tool_use_result_of_any_shape_keeps_its_line() {
        let input = [
            r#"{"type":"user","toolUseResult":"Error: File does not exist."}"#,
            r#"{"type":"user","toolUseResult":[{"type":"text","text":"call 0123456789abcdef"}]}"#,
            r#"{"type":"user","toolUseResult":{"stdout":7,"isError":true}}"#,
            r#"{"type":"user","toolUseResult":null}"#,
        ]
        .join("\n");
        let (entries, malformed) = parse_all(input.as_bytes());
        assert_eq!(entries.len(), 4);
        assert_eq!(malformed, 0, "no shape of toolUseResult may fail the line");
        assert_eq!(
            entries[0]
                .tool_use_result
                .as_ref()
                .unwrap()
                .stdout
                .as_deref(),
            Some("Error: File does not exist.")
        );
        let array = entries[1].tool_use_result.as_ref().unwrap();
        assert!(array.stdout.is_none() && array.stderr.is_none());
        assert!(!array.interrupted && array.is_error.is_none());
        assert_eq!(
            entries[2].tool_use_result.as_ref().unwrap().is_error,
            Some(true)
        );
        assert!(
            entries[2]
                .tool_use_result
                .as_ref()
                .unwrap()
                .stdout
                .is_none()
        );
        assert!(entries[3].tool_use_result.is_none());
    }
}
