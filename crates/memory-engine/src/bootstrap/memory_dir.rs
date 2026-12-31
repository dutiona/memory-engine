//! Native `.md` memory files (#551): one file, one memory.
//!
//! Claude Code keeps durable memory as flat `.md` files: a `MEMORY.md` index plus one file per fact,
//! each with shallow YAML frontmatter (`name`, `description`, `metadata.type`) and a Markdown body.
//! [`read_memory_file`] makes one memory of a fact file, dated by its frontmatter, else by its name,
//! else by its modification time. The index, which carries pointers and no memory of its own
//! (#1119), is left out, and so is an activity log that a hook keeps beside the notes (#1383).
//!
//! The frontmatter scanner here is deliberately minimal: it understands only the handful of fields
//! the native-memory schema uses, not arbitrary YAML, so the engine takes on no YAML dependency.
//! Anything it cannot parse degrades to "no frontmatter, the whole file is the body."

use std::fmt::Write as _;
use std::path::Path;

use sha2::{Digest, Sha256};

use crate::types::Timestamp;

use crate::types::lifecycle::{ImportItem, ImportMemory, MemoryItem};
use crate::types::{FactType, MEMORY_DIR};

use super::records::Mapped;

/// The index of pointers every Claude Code memory directory holds, one per
/// directory: no memory of its own (#1119). Matched against a file name, never
/// a path.
pub const MEMORY_INDEX: &str = "MEMORY.md";

/// Baseline importance for curated native-memory facts. Higher than the
/// keyword-extracted session candidates: these files are hand-authored durable
/// memory, not auto-mined episodes.
const MEMORY_IMPORTANCE: f64 = 0.6;

/// Fields lifted from a native memory `.md` file.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ParsedMemory {
    /// `name:` slug from frontmatter, if present.
    pub name: Option<String>,
    /// `description:` one-liner from frontmatter, if present.
    pub description: Option<String>,
    /// Memory `type` (`metadata.type`, or a top-level `type:`), lowercased.
    pub mem_type: Option<String>,
    /// A date parsed from a frontmatter `valid_from`/`date`/`created` field.
    pub frontmatter_date: Option<Timestamp>,
    /// Everything after the frontmatter block, trimmed. The whole input when
    /// there is no frontmatter.
    pub body: String,
}

/// Parse a native memory `.md` file into its frontmatter fields + body.
///
/// Recognizes a leading `---`-delimited block. Only the fields the
/// native-memory schema uses are extracted; unknown keys are ignored. With no
/// frontmatter (or an unterminated block) the whole input becomes `body` and
/// every field is `None`.
#[must_use]
pub fn parse_memory_file(raw: &str) -> ParsedMemory {
    let (front, body) = split_frontmatter(raw);

    let mut parsed = ParsedMemory {
        body: body.trim().to_owned(),
        ..ParsedMemory::default()
    };

    let Some(front) = front else {
        return parsed;
    };

    for line in front.lines() {
        let line = line.trim_end_matches('\r');
        let Some((key, value)) = line.split_once(':') else {
            continue;
        };
        let key = key.trim();
        let value = unquote(value.trim());
        match key {
            "name" if parsed.name.is_none() => parsed.name = nonempty(value),
            "description" if parsed.description.is_none() => parsed.description = nonempty(value),
            // `type:` appears top-level (wiki) or nested under `metadata:`
            // (native). We accept either — first non-empty wins.
            "type" if parsed.mem_type.is_none() => {
                parsed.mem_type = nonempty(value).map(|s| s.to_ascii_lowercase());
            }
            "valid_from" | "date" | "created" if parsed.frontmatter_date.is_none() => {
                parsed.frontmatter_date = parse_date(value);
                if parsed.frontmatter_date.is_none() && !value.is_empty() && value != "null" {
                    // A present-but-unparseable date is a likely authoring
                    // mistake; warn so the silent fall-through to filename/mtime
                    // is observable rather than mysterious. The value is the file's text,
                    // which the log never holds.
                    tracing::warn!(
                        key,
                        "unparseable frontmatter date; falling back to filename/mtime"
                    );
                }
            }
            _ => {}
        }
    }

    parsed
}

/// Split a leading `---` frontmatter block from the body.
///
/// Returns `(Some(frontmatter), body)` when the file opens with a `---` line and
/// has a matching closing `---`; otherwise `(None, whole_input)`, less a byte-order mark.
fn split_frontmatter(raw: &str) -> (Option<&str>, &str) {
    // Some editors (notably on Windows) prepend a UTF-8 BOM, which would sit
    // before the leading `---` and defeat frontmatter detection. Strip it first.
    let raw = raw.strip_prefix('\u{FEFF}').unwrap_or(raw);
    let after_open = if let Some(r) = raw.strip_prefix("---\n") {
        r
    } else if let Some(r) = raw.strip_prefix("---\r\n") {
        r
    } else {
        return (None, raw);
    };

    let mut search_from = 0usize;
    loop {
        let line_end = after_open[search_from..]
            .find('\n')
            .map_or(after_open.len(), |i| search_from + i);
        let line = after_open[search_from..line_end].trim_end_matches('\r');
        if line == "---" {
            let front = &after_open[..search_from];
            let body_start = if line_end < after_open.len() {
                line_end + 1
            } else {
                after_open.len()
            };
            return (Some(front), &after_open[body_start..]);
        }
        // Guard against a leading `---` that opened a horizontal rule / prose
        // document rather than frontmatter: if we hit a line that is not
        // frontmatter-shaped (blank, comment, indented/nested, list item, or a
        // `key: value`) before any closing fence, abort and treat the whole
        // input as body. Otherwise a stray `---` divider later in the prose
        // would be mistaken for the closing fence and the body above it
        // silently swallowed as frontmatter.
        let yaml_shaped = line.is_empty()
            || line.starts_with(' ')
            || line.starts_with('\t')
            || line.starts_with('#')
            || line.starts_with('-')
            || line.contains(':');
        if !yaml_shaped {
            return (None, raw);
        }
        if line_end >= after_open.len() {
            // No closing delimiter — not a frontmatter block.
            return (None, raw);
        }
        search_from = line_end + 1;
    }
}

/// Strip a single pair of surrounding ASCII quotes, if present.
fn unquote(s: &str) -> &str {
    let b = s.as_bytes();
    if b.len() >= 2
        && ((b[0] == b'"' && b[b.len() - 1] == b'"') || (b[0] == b'\'' && b[b.len() - 1] == b'\''))
    {
        &s[1..s.len() - 1]
    } else {
        s
    }
}

fn nonempty(s: &str) -> Option<String> {
    if s.is_empty() {
        None
    } else {
        Some(s.to_owned())
    }
}

/// Parse a frontmatter date: RFC-3339, then naive `YYYY-MM-DDThh:mm:ss` (as UTC),
/// then bare `YYYY-MM-DD` (→ midnight UTC). `null`/empty yields `None`.
///
/// The naive-datetime fallback mirrors the JSONL path's `parse::parse_timestamp`
/// so both importers accept the same timestamp grammar.
fn parse_date(s: &str) -> Option<Timestamp> {
    if s.is_empty() || s == "null" {
        return None;
    }
    super::parse::parse_timestamp(s).or_else(|| Timestamp::parse_date_utc(s).ok())
}

/// Map a native memory `type` to an ME [`FactType`] and a route-to-KB hint.
///
/// Routing follows the ratified ownership map (Option A): preferences →
/// Memory, durable directives → Wisdom, reference material → Knowledge. There is
/// no KB sink reachable from here yet, so `reference` facts are stored in ME
/// tagged `route: knowledge-base` for a later migration pass to relocate.
fn classify_memory_type(mem_type: Option<&str>) -> (FactType, bool) {
    match mem_type {
        Some("feedback") => (FactType::Procedural, false),
        Some("project") => (FactType::Episodic, false),
        Some("reference") => (FactType::Semantic, true),
        // `user`, unknown, or absent: a durable semantic fact, ME-resident.
        _ => (FactType::Semantic, false),
    }
}

/// Extract a `YYYY[-_]MM[-_]DD` date embedded in the file stem (e.g.
/// `project_s0_review_2026_06_14.md`) as UTC midnight.
///
/// Native memory files encode their authored date in the filename but carry no
/// frontmatter date, so this is preferred over mtime — mtime tracks in-place
/// rewrites (≈ import time), not authorship. Scans `-`/`_`-separated tokens for
/// the first valid `4-digit / 2-digit / 2-digit` run.
fn filename_date(path: &Path) -> Option<Timestamp> {
    let stem = path.file_stem()?.to_str()?;
    let tokens: Vec<&str> = stem.split(['-', '_']).collect();
    for w in tokens.windows(3) {
        let [y, m, d] = [w[0], w[1], w[2]];
        let shaped = y.len() == 4
            && m.len() == 2
            && d.len() == 2
            && [y, m, d]
                .iter()
                .all(|t| t.bytes().all(|b| b.is_ascii_digit()));
        if !shaped {
            continue;
        }
        if let (Ok(year), Ok(month), Ok(day)) = (y.parse(), m.parse(), d.parse())
            && let Some(date) = Timestamp::from_ymd_hms(year, month, day, 0, 0, 0)
        {
            return Some(date);
        }
    }
    None
}

/// The metadata names [`build_metadata`] writes: the importer's schema, which redaction never
/// renames (ADR-0009 D5's queries read them).
pub const METADATA_NAMES: &[&str] = &[
    "source",
    "file",
    "name",
    "description",
    "memory_type",
    "route",
];

/// Build the provenance metadata object for a memory-dir fact.
fn build_metadata(file: &str, parsed: &ParsedMemory, route_kb: bool) -> serde_json::Value {
    let mut metadata = serde_json::json!({
        "source": MEMORY_DIR,
        "file": file,
    });
    if let Some(name) = &parsed.name {
        metadata["name"] = serde_json::Value::String(name.clone());
    }
    if let Some(desc) = &parsed.description {
        metadata["description"] = serde_json::Value::String(desc.clone());
    }
    if let Some(mt) = &parsed.mem_type {
        metadata["memory_type"] = serde_json::Value::String(mt.clone());
    }
    if route_kb {
        metadata["route"] = serde_json::Value::String("knowledge-base".to_owned());
    }
    metadata
}

/// Whether a file's text is an activity log and no memory (#1383): at least half of its lines are
/// dated entries. Front matter keeps any file: its author made a note of it.
fn is_log(raw: &str) -> bool {
    let (None, body) = split_frontmatter(raw) else {
        return false;
    };
    let (mut lines, mut dated) = (0_usize, 0_usize);
    for line in body.lines().filter(|line| !line.trim().is_empty()) {
        lines += 1;
        dated += usize::from(is_dated_entry(line));
    }
    dated > 0 && 2 * dated >= lines
}

/// Whether `line` starts as `- [2026-10-05 14:00` does.
fn is_dated_entry(line: &str) -> bool {
    const SHAPE: &[u8] = b"- [0000-00-00 00:00";
    line.len() >= SHAPE.len()
        && line.bytes().zip(SHAPE).all(|(byte, &shape)| {
            if shape == b'0' {
                byte.is_ascii_digit()
            } else {
                byte == shape
            }
        })
}

/// Read one native memory file, named `name`, from its text `raw`, without redacting or embedding.
///
/// The memory is the file's body, routed by its memory type (`feedback` Procedural, `project`
/// Episodic, any other Semantic, `reference` tagged `route: knowledge-base`), dated by its
/// frontmatter, else its file name, else `fallback`, and described by its metadata. `None` for
/// the `MEMORY.md` index — a file named exactly `MEMORY.md` (both callers pass the file name,
/// so an index at any depth is skipped) — for an empty body, such as a
/// frontmatter-only stub, and for an activity log: a file without frontmatter of which at least
/// half of the lines that are not blank start as `- [2026-10-05 14:00` does.
///
/// # Examples
///
/// ```
/// use memory_engine::types::Timestamp;
/// use memory_engine::bootstrap::memory_item;
/// use memory_engine::types::FactType;
///
/// let mtime = Timestamp::from_ymd_hms(2026, 3, 1, 0, 0, 0).unwrap();
/// let raw = "---\nname: tests-first\nmetadata:\n  type: feedback\n---\nWrite the test first.\n";
/// let item = memory_item("feedback_2026_02_14.md", raw, mtime).unwrap();
/// assert_eq!(item.fact_type, FactType::Procedural);
/// assert_eq!(item.time, Timestamp::from_ymd_hms(2026, 2, 14, 0, 0, 0).unwrap());
/// assert_eq!(item.metadata["file"], "feedback_2026_02_14.md");
/// assert!(memory_item("stub.md", "---\nname: stub\n---\n", mtime).is_none());
/// assert!(memory_item("MEMORY.md", "- [a](a.md)\n", mtime).is_none());
/// assert!(memory_item("activity.md", "# activity\n\n- [2026-10-05 14:00] a commit\n", mtime).is_none());
/// ```
#[must_use]
pub fn memory_item(name: &str, raw: &str, fallback: Timestamp) -> Option<MemoryItem> {
    if name == MEMORY_INDEX || is_log(raw) {
        return None;
    }
    let parsed = parse_memory_file(raw);
    if parsed.body.is_empty() {
        return None;
    }
    // Backdate priority: frontmatter date > filename-encoded date > the caller's fallback (the
    // file mtime). Native memory files carry no frontmatter date but encode the authored date
    // in the filename; mtime tracks in-place rewrites (≈ import time), so it comes last.
    let time = parsed
        .frontmatter_date
        .or_else(|| filename_date(Path::new(name)))
        .unwrap_or(fallback);
    let (fact_type, route_kb) = classify_memory_type(parsed.mem_type.as_deref());
    Some(MemoryItem {
        metadata: build_metadata(name, &parsed, route_kb),
        text: parsed.body,
        fact_type,
        importance: MEMORY_IMPORTANCE,
        time,
    })
}

/// Read one memory file, named `name`, filed under the scope path `home`, with the copy's
/// modification time `mtime` as its last date (#1026).
///
/// `MEMORY.md` is skipped as `index`, an activity log as `log`, and a file with an empty body (a
/// frontmatter-only stub) as `empty`. Otherwise the file is one [`ImportMemory`], typed and dated by
/// [`memory_item`]. Its event ID is `bf.m.` and the first 24 hex digits of the SHA-256 of its
/// home, a zero byte, its name, a zero byte and its body, so the same file re-sent is one
/// memory and the same body under two names or two projects is two; its digest is the
/// body's SHA-256.
///
/// # Errors
///
/// `"not UTF-8"` when the body is not UTF-8.
///
/// # Examples
///
/// ```
/// use memory_engine::types::Timestamp;
/// use memory_engine::types::lifecycle::ImportItem;
/// use memory_engine::bootstrap::read_memory_file;
///
/// let body = b"---\nname: tests-first\nmetadata:\n  type: feedback\n---\nWrite the test first.\n";
/// let mapped = read_memory_file("feedback_tests.md", "user:alice/project:p", body, Timestamp::now())?;
/// let ImportItem::Memory(memory) = &mapped.items[0] else { panic!("a memory") };
/// assert!(memory.event_id.starts_with("bf.m."));
/// assert_eq!(memory.item.text, "Write the test first.");
/// assert!(read_memory_file("MEMORY.md", "user:alice/project:p", b"- [a](a.md)\n", Timestamp::now())?.items.is_empty());
/// # Ok::<(), &'static str>(())
/// ```
pub fn read_memory_file(
    name: &str,
    home: &str,
    body: &[u8],
    mtime: Timestamp,
) -> std::result::Result<Mapped, &'static str> {
    let text = std::str::from_utf8(body).map_err(|_| "not UTF-8")?;
    let mut mapped = Mapped {
        lines: text.lines().filter(|l| !l.trim().is_empty()).count(),
        ..Mapped::default()
    };
    let item = memory_item(name, text, mtime);
    let Some(item) = item else {
        let reason = if name == MEMORY_INDEX {
            "index"
        } else if is_log(text) {
            "log"
        } else {
            "empty"
        };
        mapped.skipped.insert(reason, 1);
        return Ok(mapped);
    };
    let mut key = Sha256::new();
    for part in [home.as_bytes(), b"\0", name.as_bytes(), b"\0", body] {
        key.update(part);
    }
    let event_id = key.finalize()[..12]
        .iter()
        .fold(String::from("bf.m."), |mut id, b| {
            let _ = write!(id, "{b:02x}");
            id
        });
    mapped.items.push(ImportItem::Memory(ImportMemory {
        event_id,
        body_sha256: Sha256::digest(body).into(),
        body_size: body.len() as u64,
        item,
    }));
    Ok(mapped)
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use super::*;

    #[test]
    fn parses_native_memory_frontmatter() {
        let raw = "---\n\
            name: stream-b-handoff\n\
            description: \"resume pointer for Stream B\"\n\
            metadata:\n  \
              node_type: memory\n  \
              type: project\n\
            ---\n\
            The body of the memory.\nSecond line.\n";
        let p = parse_memory_file(raw);
        assert_eq!(p.name.as_deref(), Some("stream-b-handoff"));
        assert_eq!(
            p.description.as_deref(),
            Some("resume pointer for Stream B")
        );
        assert_eq!(p.mem_type.as_deref(), Some("project"));
        assert_eq!(p.body, "The body of the memory.\nSecond line.");
    }

    #[test]
    fn parses_top_level_type_and_date() {
        let raw = "---\n\
            type: Reference\n\
            valid_from: 2026-03-01\n\
            ---\nbody\n";
        let p = parse_memory_file(raw);
        assert_eq!(p.mem_type.as_deref(), Some("reference")); // lowercased
        let d = p.frontmatter_date.expect("date parsed");
        assert_eq!(d.to_rfc3339(), "2026-03-01T00:00:00+00:00");
    }

    #[test]
    fn rfc3339_frontmatter_date() {
        let raw = "---\ncreated: 2026-06-16T09:30:00+00:00\n---\nx\n";
        let p = parse_memory_file(raw);
        assert_eq!(
            p.frontmatter_date.unwrap().to_rfc3339(),
            "2026-06-16T09:30:00+00:00"
        );
    }

    #[test]
    fn naive_datetime_parses_as_utc() {
        // Grammar parity with the JSONL path's parse_timestamp.
        let d = parse_date("2024-05-01T10:30:00").expect("naive datetime parses");
        assert_eq!(d.to_rfc3339(), "2024-05-01T10:30:00+00:00");
    }

    #[test]
    fn filename_date_extracts_embedded_date() {
        use std::path::Path;
        assert_eq!(
            filename_date(Path::new("/m/project_s0_review_2026_06_14.md"))
                .unwrap()
                .to_rfc3339(),
            "2026-06-14T00:00:00+00:00"
        );
        // Hyphen separators also work.
        assert_eq!(
            filename_date(Path::new("note-2024-05-01-final.md"))
                .unwrap()
                .to_rfc3339(),
            "2024-05-01T00:00:00+00:00"
        );
        // No embedded date → None; an impossible date is rejected, not mis-dated.
        assert!(filename_date(Path::new("MEMORY.md")).is_none());
        assert!(filename_date(Path::new("x_2024_13_40.md")).is_none());
    }

    #[test]
    fn bom_prefixed_frontmatter_parses() {
        // A UTF-8 BOM before the leading `---` must not defeat detection.
        let raw = "\u{FEFF}---\nname: x\nmetadata:\n  type: user\n---\nbody text\n";
        let p = parse_memory_file(raw);
        assert_eq!(p.name.as_deref(), Some("x"));
        assert_eq!(p.mem_type.as_deref(), Some("user"));
        assert_eq!(p.body, "body text");
    }

    #[test]
    fn no_frontmatter_whole_file_is_body() {
        let raw = "# MEMORY index\n- [a](a.md) — hook\n";
        let p = parse_memory_file(raw);
        assert!(p.name.is_none());
        assert!(p.mem_type.is_none());
        assert!(p.frontmatter_date.is_none());
        assert_eq!(p.body, "# MEMORY index\n- [a](a.md) — hook");
    }

    #[test]
    fn unterminated_frontmatter_is_not_parsed() {
        // Opens with `---` but never closes — treat the whole thing as body.
        let raw = "---\nname: x\nbody with no closing fence\n";
        let p = parse_memory_file(raw);
        assert!(p.name.is_none());
        assert!(p.body.starts_with("---"));
    }

    #[test]
    fn leading_rule_with_later_divider_keeps_body() {
        // A prose doc that merely OPENS with a `---` rule and has another `---`
        // divider further down must NOT be parsed as frontmatter — otherwise the
        // prose above the second `---` is silently swallowed. The non-YAML first
        // body line aborts frontmatter detection (regression: metadata leak/data
        // loss found in review).
        let raw = "---\nThis is prose, not frontmatter.\n\n---\n\nMore prose.\n";
        let p = parse_memory_file(raw);
        assert!(p.name.is_none());
        assert!(p.mem_type.is_none());
        assert!(
            p.body.contains("This is prose, not frontmatter."),
            "body above the divider must be preserved, got: {:?}",
            p.body
        );
        assert!(p.body.contains("More prose."));
    }

    #[test]
    fn null_date_yields_none() {
        let raw = "---\nvalid_to: null\ndate: null\n---\nbody\n";
        let p = parse_memory_file(raw);
        assert!(p.frontmatter_date.is_none());
    }

    /// The pure part of the import: the routing table, the date priority (frontmatter, then the
    /// file name, then the fallback), the metadata members, and nothing for an empty body.
    #[test]
    fn memory_item_types_dates_and_describes() {
        let day = |m, d| Timestamp::from_ymd_hms(2026, m, d, 0, 0, 0).unwrap();
        let fallback = Timestamp::from_ymd_hms(2026, 3, 1, 12, 0, 0).unwrap();
        let file = |kind: &str, extra: &str| {
            format!("---\nname: n\ndescription: d\n{extra}metadata:\n  type: {kind}\n---\n\nbody\n")
        };
        for (kind, fact_type, route) in [
            ("user", FactType::Semantic, false),
            ("feedback", FactType::Procedural, false),
            ("project", FactType::Episodic, false),
            ("reference", FactType::Semantic, true),
            ("other", FactType::Semantic, false),
        ] {
            let item = memory_item("m.md", &file(kind, ""), fallback).unwrap();
            assert_eq!(item.fact_type, fact_type, "{kind}");
            assert_eq!(item.text, "body", "{kind}");
            assert!((item.importance - MEMORY_IMPORTANCE).abs() < f64::EPSILON);
            let mut want = serde_json::json!({
                "source": "memory-dir", "file": "m.md", "name": "n", "description": "d",
                "memory_type": kind,
            });
            if route {
                want["route"] = "knowledge-base".into();
            }
            assert_eq!(item.metadata, want, "{kind}");
        }

        let dated = file("user", "created: 2026-02-01\n");
        assert_eq!(
            memory_item("note_2026_01_10.md", &dated, fallback)
                .unwrap()
                .time,
            day(2, 1)
        );
        let undated = file("user", "");
        assert_eq!(
            memory_item("note_2026_01_10.md", &undated, fallback)
                .unwrap()
                .time,
            day(1, 10)
        );
        assert_eq!(
            memory_item("note.md", &undated, fallback).unwrap().time,
            fallback
        );

        assert!(memory_item("e.md", "---\nname: e\n---\n", fallback).is_none());
        assert!(memory_item("e.md", "  \n", fallback).is_none());
    }

    #[test]
    fn classify_routes_reference_to_kb() {
        assert_eq!(
            classify_memory_type(Some("user")),
            (FactType::Semantic, false)
        );
        assert_eq!(
            classify_memory_type(Some("feedback")),
            (FactType::Procedural, false)
        );
        assert_eq!(
            classify_memory_type(Some("project")),
            (FactType::Episodic, false)
        );
        assert_eq!(
            classify_memory_type(Some("reference")),
            (FactType::Semantic, true)
        );
        assert_eq!(classify_memory_type(None), (FactType::Semantic, false));
    }

    // --- read_memory_file (#1026) ---

    const HOME: &str = "user:alice/project:p";

    fn fixture(name: &str) -> Vec<u8> {
        let dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../memory-engine-mcp/tests/fixtures/claude-code-memory");
        std::fs::read(dir.join(name)).unwrap()
    }

    fn mtime() -> Timestamp {
        Timestamp::from_ymd_hms(2026, 3, 20, 8, 0, 0).unwrap()
    }

    fn one(mapped: &Mapped) -> &ImportMemory {
        match mapped.items.as_slice() {
            [ImportItem::Memory(memory)] => memory,
            other => panic!("one memory, got {other:?}"),
        }
    }

    #[test]
    fn the_index_and_an_empty_memory_are_skipped() {
        let index = read_memory_file("MEMORY.md", HOME, &fixture("MEMORY.md"), mtime()).unwrap();
        assert_eq!(index.items.len(), 0);
        assert_eq!(index.skipped.get("index"), Some(&1));
        let name = "project_empty_stub.md";
        let empty = read_memory_file(name, HOME, &fixture(name), mtime()).unwrap();
        assert_eq!(empty.items.len(), 0);
        assert_eq!(empty.skipped.get("empty"), Some(&1));
    }

    const LOG: &str = "# activity\n\n- [2026-10-05 22:06 UTC] (5c0b84dc) Created a.md in b\n";

    #[test]
    fn an_activity_log_is_skipped() {
        let long = format!(
            "{LOG}a line the hook copied\n- [2026-10-06 08:00 UTC] (5c0b84dc) Tests passed\n"
        );
        let marked = format!("\u{FEFF}{}", &LOG["# activity\n\n".len()..]);
        for body in [LOG, &long, &marked, &LOG.replace('\n', "\r\n")] {
            let mapped = read_memory_file("activity.md", HOME, body.as_bytes(), mtime()).unwrap();
            assert_eq!(mapped.items.len(), 0, "{body:?}");
            assert_eq!(mapped.skipped.get("log"), Some(&1), "{body:?}");
        }
    }

    #[test]
    fn a_note_with_dates_is_a_memory() {
        let front = "---\nname: decisions\n---\n";
        for body in [
            "# release\n\nTag on Mondays.\n- [2026-10-05 22:06] the last one\nNever on a Friday.\n",
            "- [2026-10-05] never tag on a Friday\n",
            "- [2026-10-05 é22:06] never tag on a Friday\n",
            &format!("{front}{LOG}"),
            &format!("\u{FEFF}{front}{LOG}"),
        ] {
            let mapped = read_memory_file("m.md", HOME, body.as_bytes(), mtime()).unwrap();
            assert!(!one(&mapped).item.text.is_empty(), "{body:?}");
        }
    }

    #[test]
    fn a_memory_file_is_one_memory_with_its_type() {
        let name = "feedback_tests_first.md";
        let body = fixture(name);
        let mapped = read_memory_file(name, HOME, &body, mtime()).unwrap();
        let memory = one(&mapped);
        assert_eq!(memory.item.fact_type, FactType::Procedural);
        assert!(memory.item.text.starts_with("Write the failing test first"));
        assert_eq!(memory.item.time, mtime(), "no other date: the copy's mtime");
        assert_eq!(memory.item.metadata["memory_type"], "feedback");
        assert_eq!(memory.body_sha256, <[u8; 32]>::from(Sha256::digest(&body)));
        let id = &memory.event_id;
        assert!(
            id.starts_with("bf.m.")
                && id.len() == 5 + 24
                && id[5..].bytes().all(|b| b.is_ascii_hexdigit()),
            "{id}"
        );

        let again = read_memory_file(name, HOME, &body, mtime()).unwrap();
        assert_eq!(
            &one(&again).event_id,
            id,
            "the same file re-sent is one memory"
        );
        let twin = "feedback_red_before_green.md";
        let twin = read_memory_file(twin, HOME, &fixture(twin), mtime()).unwrap();
        assert_eq!(one(&twin).item.text, memory.item.text, "one body");
        assert_ne!(&one(&twin).event_id, id, "two names are two memories");
        let elsewhere = read_memory_file(name, "user:alice/project:q", &body, mtime()).unwrap();
        assert_ne!(
            &one(&elsewhere).event_id,
            id,
            "two projects are two memories"
        );

        let dated = "project_release_2026_03_14.md";
        let dated = read_memory_file(dated, HOME, &fixture(dated), mtime()).unwrap();
        assert_eq!(
            one(&dated).item.time,
            Timestamp::from_ymd_hms(2026, 3, 14, 0, 0, 0).unwrap()
        );
        assert_eq!(one(&dated).item.fact_type, FactType::Episodic);
    }

    #[test]
    fn a_memory_file_that_is_not_utf8_is_refused() {
        assert_eq!(
            read_memory_file("m.md", HOME, b"\xff\xfe", mtime()).unwrap_err(),
            "not UTF-8"
        );
    }
}
