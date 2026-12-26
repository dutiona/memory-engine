//! A private key as one block (#1319): from its BEGIN marker to its END marker, or to the last
//! full line that follows when the text is cut short. `docs/reference/redaction.md`, "Private
//! keys", states the rule, which knowledge-base ports. Every stretch of text is read once.

use super::Runs;

/// The shortest run that counts as a line of a key's body between its two markers.
const LINE: usize = 16;
/// The shortest that does without an END marker: a full line of a key is 64.
const FULL: usize = 40;
/// The most characters between two lines of a cut key: a break, a prefix, an escape.
const GAP: usize = 16;
const LONGEST_LABEL: usize = 64;

/// `-----BEGIN <label>-----` or `-----END <label>-----`, anywhere on its line.
struct Marker {
    start: usize,
    end: usize,
    begin: bool,
    private: bool,
}

/// The private keys of `text` as byte ranges, in order.
pub(super) fn detect(text: &str) -> Vec<(usize, usize)> {
    let markers = markers(text);
    let mut keys = Vec::new();
    for (i, begin) in markers.iter().enumerate() {
        if !(begin.begin && begin.private) {
            continue;
        }
        let end = match markers.get(i + 1) {
            Some(end) if end.private && !end.begin => {
                is_body(&text[begin.end..end.start]).then_some(end.end)
            }
            next => cut(&text[begin.end..next.map_or(text.len(), |n| n.start)])
                .map(|len| begin.end + len),
        };
        keys.extend(end.map(|end| (begin.start, end)));
    }
    keys
}

fn markers(text: &str) -> Vec<Marker> {
    let mut out = Vec::new();
    let mut pos = 0;
    while let Some(start) = text[pos..].find("-----").map(|i| pos + i) {
        pos = start + 1;
        let rest = &text[start + 5..];
        let Some((begin, label)) = rest
            .strip_prefix("BEGIN ")
            .map(|label| (true, label))
            .or_else(|| rest.strip_prefix("END ").map(|label| (false, label)))
        else {
            continue;
        };
        let len = label
            .bytes()
            .take(LONGEST_LABEL + 1)
            .take_while(|b| b.is_ascii_alphanumeric() || *b == b' ')
            .count();
        if (1..=LONGEST_LABEL).contains(&len) && label[len..].starts_with("-----") {
            pos = text.len() - label.len() + len + 5;
            out.push(Marker {
                start,
                end: pos,
                begin,
                private: label[..len].contains("PRIVATE KEY"),
            });
        }
    }
    out
}

fn runs(text: &str) -> Vec<(usize, usize)> {
    let runs = Runs::new(text, |c| {
        c.is_ascii_alphanumeric() || matches!(c, '+' | '/' | '=')
    });
    runs.starts.into_iter().zip(runs.ends).collect()
}

/// Whether lines of base64 are at least half of what stands between a key's markers: prose or
/// code that names both of them is no key.
fn is_body(between: &str) -> bool {
    let lines: usize = runs(between)
        .iter()
        .map(|(start, end)| end - start)
        .filter(|len| *len >= LINE)
        .sum();
    lines > 0 && lines * 2 >= between.chars().count()
}

/// The length of a key's full lines at the start of `rest`, which holds no END marker. A link
/// before a line means that the marker was only named.
fn cut(rest: &str) -> Option<usize> {
    let mut len = None;
    for (start, end) in runs(rest) {
        let from = len.unwrap_or(0);
        // Up to the run's end: a link's slashes are characters of the run.
        if rest[from..start].chars().count() > GAP || rest[from..end].contains("://") {
            break;
        }
        if end - start >= FULL {
            len = Some(end);
        }
    }
    len
}
