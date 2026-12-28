//! A Claude Code tool call as neutral content, from a hook or a transcript alike: the activity
//! filter (the ignore list and the 300 s duplicate window), the paths a call touches, and the call
//! line its result opens with (ADR-0020 §11).

use serde_json::Value;

use crate::types::lifecycle::{Content, ToolOutcome};

/// Tools whose calls are formatting or lint fixes: stored as events, kept out of the activity
/// stream. A case-insensitive substring of the tool name.
const IGNORED: [&str; 4] = ["prettier", "eslint_fix", "ruff_format", "clang_format"];

/// The window in which a repeated call is one activity.
const DEDUP_WINDOW_SECS: i64 = 300;

/// No file path is longer than this, so a longer string is not one.
const PATH_MAX: usize = 4096;

/// A finished tool call as neutral content, from a hook or a transcript alike.
///
/// It holds the paths the call touches, the call line its result opens with (read before any cut), and
/// the activity window of a tool that is not ignored.
#[must_use]
pub fn tool_content(
    tool: String,
    input: Value,
    result: Option<String>,
    outcome: ToolOutcome,
) -> Content {
    let lowered = tool.to_lowercase();
    let ignored = IGNORED.iter().any(|name| lowered.contains(name));
    Content::ToolUse {
        paths: touched_paths(&tool, &input),
        call: result.as_deref().and_then(call_line),
        dedup_window_secs: (!ignored).then_some(DEDUP_WINDOW_SECS),
        tool,
        input,
        result,
        outcome,
    }
}

/// A tool response as text: a string as it is, the text blocks of an MCP result joined by line
/// breaks, any other value as compact JSON.
#[must_use]
pub fn result_text(response: &Value) -> Option<String> {
    match response {
        Value::Null => None,
        Value::String(s) => Some(s.clone()),
        Value::Array(blocks) => {
            let texts: Vec<&str> = blocks
                .iter()
                .filter(|b| b.get("type").and_then(Value::as_str) == Some("text"))
                .filter_map(|b| b.get("text").and_then(Value::as_str))
                .collect();
            (!texts.is_empty()).then(|| texts.join("\n"))
        }
        other => Some(other.to_string()),
    }
}

/// The call ID of ADR-0020 §8: the first line of the text is `call ` and 16 lowercase hex
/// digits, exactly. Read before any redaction or cut, which would lose it.
fn call_line(result: &str) -> Option<String> {
    let line = result.split('\n').next()?;
    let id = line.strip_prefix("call ")?;
    (id.len() == 16 && id.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')))
        .then(|| id.to_owned())
}

/// The path tokens a call touches, as it spelled them; the core decides which are sensitive.
/// Every string of the input, whole (a path may hold a space), and every word of a shell
/// command. A bare name relative to the call's working directory holds no `/` and no leading
/// dot, so no shape narrows the candidates. The rule errs wide: over-stubbing loses one
/// excerpt, a missed path leaks one.
fn touched_paths(tool: &str, input: &Value) -> Vec<String> {
    let mut paths = Vec::new();
    collect(tool == "Bash", input, &mut paths);
    paths
}

fn collect(shell: bool, value: &Value, paths: &mut Vec<String>) {
    match value {
        Value::String(s) => {
            if s.len() <= PATH_MAX {
                paths.push(s.clone());
            }
        }
        Value::Array(items) => items.iter().for_each(|v| collect(shell, v, paths)),
        Value::Object(members) => {
            for (name, v) in members {
                match v {
                    Value::String(command) if shell && name == "command" => {
                        paths.extend(words(command));
                    }
                    _ => collect(shell, v, paths),
                }
            }
        }
        _ => {}
    }
}

/// The words of a shell command, split the shell's way: whitespace and `;|&<>()` outside quotes
/// end a word, `'…'` and `"…"` group, a backslash escapes. An unquoted `=` also ends a word, so
/// `X=.env` and `--file=/etc/x` yield their value.
fn words(command: &str) -> Vec<String> {
    let mut words = Vec::new();
    let mut word = String::new();
    let mut quote: Option<char> = None;
    let mut chars = command.chars();
    let mut flush = |word: &mut String| {
        if !word.is_empty() && word.len() <= PATH_MAX {
            words.push(std::mem::take(word));
        }
        word.clear();
    };
    while let Some(c) = chars.next() {
        match (quote, c) {
            (None, '\\') => word.extend(chars.next()),
            (Some('"'), '\\') => match chars.next() {
                Some(next @ ('"' | '\\' | '$' | '`')) => word.push(next),
                Some(next) => {
                    word.push('\\');
                    word.push(next);
                }
                None => word.push('\\'),
            },
            (Some(q), _) if c == q => quote = None,
            (None, '\'' | '"') => quote = Some(c),
            (None, _) if c.is_whitespace() || ";|&<>()=".contains(c) => flush(&mut word),
            _ => word.push(c),
        }
    }
    flush(&mut word);
    words
}
