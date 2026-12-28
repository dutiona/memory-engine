//! The bounded walk over a JSON Lines file, and two rules of Claude Code's own: how it dates an entry
//! and how it marks an interrupt.

use std::io::{BufRead, Read};

use crate::types::Timestamp;

/// The prefix Claude Code writes when the user interrupts a turn.
pub const INTERRUPTED: &str = "[Request interrupted by user";

/// Whether a tool result records a user interrupt (#1154).
///
/// An object records one when its `interrupted` is `true`, a text when it opens with
/// [`INTERRUPTED`]: a string, or an array whose first `text` block (with a string `text`) does.
/// A call is interrupted when its `toolUseResult` or its `tool_result` block's `content` records
/// one.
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

/// Maximum bytes buffered for a single JSONL line.
///
/// `BufRead::lines()` grows one `String` per line with no ceiling, so a hostile
/// (or corrupt) file containing a single newline-free run would force an
/// allocation proportional to its size — an unbounded-memory `DoS` on otherwise
/// best-effort parsing. Any logical line longer than this cap is drained and
/// skipped as malformed rather than buffered.
///
/// 8 MiB is generously above any legitimate Claude Code session line (whole
/// tool outputs and message payloads sit well under it) while bounding the
/// worst-case working set to a constant.
pub const MAX_JSONL_LINE_BYTES: usize = 8 * 1024 * 1024;

/// The most JSON objects a reader takes from one file (#293).
///
/// 1,000,000 is far beyond any genuine session, and bounds what each pass over them costs. A file that
/// holds more is refused whole, never imported as its first ones (#1190).
pub const MAX_ENTRIES: usize = 1_000_000;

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

/// The JSON objects of a JSON Lines stream.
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
/// (`read_until`/`fill_buf`/`consume`). `0` is the "no per-stream limit" sentinel,
/// mapped to the maximum so `Read::take` does not read *nothing*.
fn stream(reader: impl std::io::BufRead, max_bytes: u64) -> impl std::io::BufRead {
    let cap = if max_bytes == 0 { u64::MAX } else { max_bytes };
    std::io::BufReader::new(reader.take(cap))
}

/// The bounded line loop: each non-empty line within `cap` bytes, as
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

#[cfg(test)]
mod tests {
    use super::*;

    /// An oversized line is drained to its newline and counted once, at the end of the file too; one of
    /// exactly the cap is read.
    #[test]
    fn an_oversized_line_is_skipped_and_the_next_one_read() {
        let line = r#"{"type":"user"}"#;
        let big = "x".repeat(200);
        let (objects, malformed, _) =
            read_json_lines_capped(format!("{big}\n{line}\n").as_bytes(), 15, 0);
        assert_eq!((objects.len(), malformed), (1, 1));
        let (objects, malformed, _) = read_json_lines_capped(big.as_bytes(), 16, 0);
        assert_eq!((objects.len(), malformed), (0, 1));
    }

    /// The bounds of every reader: an oversized line is skipped,
    /// counted and resynchronized; the stream and object caps hold; a line that is not UTF-8,
    /// not JSON or not an object is counted; line numbers count every line, empty ones included.
    #[test]
    fn read_json_lines_keeps_its_bounds() {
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
}
