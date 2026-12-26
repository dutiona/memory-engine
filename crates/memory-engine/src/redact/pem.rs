//! Private keys as blocks (#1319): from their BEGIN line to their END line, or as much of one as
//! the text holds. `docs/reference/redaction.md`, "Private keys", states the rule, which
//! knowledge-base ports. Every scan is one pass over the text.

/// A run that alone tells a key's body: the shortest full line of one is 64.
const FULL: usize = 40;
/// The shortest run that counts as a line of a body once something else tells it is one.
const LINE: usize = 16;
/// The most characters between two lines: a break, indentation, a line number, a quote mark.
const GAP: usize = 16;
/// The longest stretch between the last full line and where the block or the text ends.
const LAST: usize = 64;
/// Fewer distinct characters than this is a drawn body (`AAAA…`), not a key's.
const DISTINCT: usize = 8;
const LONGEST_LABEL: usize = 64;

const DASHES: &str = "-----";
const ENTROPY: &str = "[REDACTED:high-entropy]";
/// What replaced a BEGIN line before the rule took the block.
const OLD_HEADER: &str = "[REDACTED:private-key-header]";

/// What a text holds, as sorted, disjoint byte ranges.
#[derive(Default)]
pub(super) struct Blocks {
    /// Private keys, whole or cut.
    pub private: Vec<(usize, usize)>,
    /// Certificates, public keys and signatures with both their markers.
    pub public: Vec<(usize, usize)>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Kind {
    Private,
    Public,
    Other,
}

struct Marker {
    start: usize,
    end: usize,
    begin: bool,
    kind: Kind,
    /// The placeholder of a BEGIN line, whose label is gone.
    replaced: bool,
}

/// A run of `[A-Za-z0-9+/=]`, or one `high-entropy` placeholder.
#[derive(Clone, Copy)]
struct Run {
    start: usize,
    end: usize,
    placeholder: bool,
}

impl Run {
    const fn full(self) -> bool {
        self.placeholder || self.end - self.start >= FULL
    }

    /// A line of a body between two others: a word of prose has one case, or no digit.
    fn line(self, text: &str) -> bool {
        self.full() || (self.end - self.start >= LINE && self.mixed(text))
    }

    fn mixed(self, text: &str) -> bool {
        let b = &text.as_bytes()[self.start..self.end];
        b.iter().any(u8::is_ascii_uppercase)
            && b.iter().any(u8::is_ascii_lowercase)
            && b.iter()
                .any(|b| b.is_ascii_digit() || matches!(b, b'+' | b'/'))
    }

    /// Long enough to be a word, with a letter: a line number or an escape's `n` is not.
    fn wordy(self, text: &str) -> bool {
        self.placeholder
            || (self.end - self.start >= 3
                && text.as_bytes()[self.start..self.end]
                    .iter()
                    .any(u8::is_ascii_alphabetic))
    }
}

pub(super) fn detect(text: &str) -> Blocks {
    let markers = markers(text);
    let mut blocks = Blocks::default();
    if markers.is_empty() {
        return blocks;
    }
    let runs = runs(text);
    // The runs between two positions: the regions asked for are disjoint.
    let between = |from: usize, to: usize| {
        let first = runs.partition_point(|r| r.start < from);
        let last = runs.partition_point(|r| r.end <= to);
        &runs[first..last.max(first)]
    };
    let mut i = 0;
    while i < markers.len() {
        let marker = &markers[i];
        let next = markers.get(i + 1);
        let closed = marker.begin && next.is_some_and(|n| !n.begin && n.kind == marker.kind);
        match (marker.kind, next) {
            (Kind::Public, Some(end)) if closed => {
                blocks.public.push((marker.start, end.end));
                i += 1;
            }
            (Kind::Private, Some(end)) if closed => {
                if is_body(text, marker.end, end.start, between(marker.end, end.start)) {
                    blocks.private.push((marker.start, end.end));
                }
                i += 1;
            }
            // A certificate whose BEGIN line an older version replaced.
            (Kind::Private, Some(end))
                if marker.replaced && !end.begin && end.kind == Kind::Public => {}
            (Kind::Private, _) if marker.begin => {
                let edge = next.map_or(text.len(), |n| n.start);
                if let Some(end) = cut(text, marker.end, edge, between(marker.end, edge)) {
                    blocks.private.push((marker.start, end));
                }
            }
            (Kind::Private, _) => {
                let edge = if i == 0 { 0 } else { markers[i - 1].end };
                if let Some(start) = tail(text, edge, marker.start, between(edge, marker.start)) {
                    blocks.private.push((start, marker.end));
                }
            }
            _ => {}
        }
        i += 1;
    }
    blocks
}

/// Every BEGIN and END marker, wherever it stands on its line, and every replaced BEGIN line.
fn markers(text: &str) -> Vec<Marker> {
    let mut out = Vec::new();
    let mut pos = 0;
    while let Some(at) = text[pos..].find(['-', '[']).map(|i| pos + i) {
        let rest = &text[at..];
        pos = at + 1;
        if rest.starts_with(OLD_HEADER) {
            pos = at + OLD_HEADER.len();
            out.push(Marker {
                start: at,
                end: pos,
                begin: true,
                kind: Kind::Private,
                replaced: true,
            });
            continue;
        }
        let Some((begin, label_at)) = [("-----BEGIN ", true), ("-----END ", false)]
            .into_iter()
            .find_map(|(open, begin)| rest.starts_with(open).then_some((begin, at + open.len())))
        else {
            continue;
        };
        let label = text.as_bytes()[label_at..]
            .iter()
            .take(LONGEST_LABEL + 1)
            .take_while(|b| b.is_ascii_alphanumeric() || **b == b' ')
            .count();
        let label_end = label_at + label;
        if label == 0 || label > LONGEST_LABEL || !text[label_end..].starts_with(DASHES) {
            continue;
        }
        let label = &text[label_at..label_end];
        pos = label_end + DASHES.len();
        out.push(Marker {
            start: at,
            end: pos,
            begin,
            kind: if label.contains("PRIVATE KEY") {
                Kind::Private
            } else if ["CERTIFICATE", "PUBLIC KEY", "SIGNATURE"]
                .iter()
                .any(|public| label.contains(public))
            {
                Kind::Public
            } else {
                Kind::Other
            },
            replaced: false,
        });
    }
    out
}

fn runs(text: &str) -> Vec<Run> {
    let b = text.as_bytes();
    let mut out = Vec::new();
    let mut i = 0;
    while i < b.len() {
        let start = i;
        if b[i] == b'[' && b[i..].starts_with(ENTROPY.as_bytes()) {
            i += ENTROPY.len();
            out.push(Run {
                start,
                end: i,
                placeholder: true,
            });
            continue;
        }
        while i < b.len() && (b[i].is_ascii_alphanumeric() || matches!(b[i], b'+' | b'/' | b'=')) {
            i += 1;
        }
        if i > start {
            out.push(Run {
                start,
                end: i,
                placeholder: false,
            });
        } else {
            i += 1;
        }
    }
    out
}

/// Whether what stands between a private key's two markers is its body: its lines are at least
/// half of it, whatever prefix, armor header or escape stands around them.
fn is_body(text: &str, from: usize, to: usize, runs: &[Run]) -> bool {
    let mut held = 0;
    let mut seen = [false; 128];
    let mut replaced = false;
    for run in runs {
        if run.placeholder || run.end - run.start >= LINE {
            held += run.end - run.start;
            replaced |= run.placeholder;
            for &b in &text.as_bytes()[run.start..run.end] {
                seen[usize::from(b & 0x7f)] = true;
            }
        }
    }
    held > 0
        && held * 2 >= chars(text, from, to)
        && (replaced || seen.iter().filter(|s| **s).count() >= DISTINCT)
}

/// Where a key without its END marker ends, when a full line follows its BEGIN.
fn cut(text: &str, from: usize, edge: usize, runs: &[Run]) -> Option<usize> {
    let mut end = None;
    for run in runs {
        if chars(text, end.unwrap_or(from), run.start) > GAP {
            break;
        }
        if run.full() || (end.is_some() && run.line(text)) {
            end = Some(run.end);
        }
    }
    let end = end?;
    // The last line, shorter still, up to where the text or a cut END marker stops it.
    let stop = text[end..edge].find(DASHES).map_or(edge, |i| end + i);
    let mut words = runs
        .iter()
        .filter(|r| r.start >= end && r.end <= stop && r.wordy(text));
    match (words.next(), words.next()) {
        (Some(last), None) if last.mixed(text) && chars(text, end, stop) <= LAST => Some(last.end),
        _ => Some(end),
    }
}

/// Where a key without its BEGIN marker starts, when a full line stands before its END. The
/// marker tells the short last line, so that one needs no other sign.
fn tail(text: &str, edge: usize, to: usize, runs: &[Run]) -> Option<usize> {
    let last = runs.iter().rposition(|r| r.full())?;
    let after = &runs[last + 1..];
    if chars(text, runs[last].end, to) > LAST || after.iter().filter(|r| r.wordy(text)).count() > 1
    {
        return None;
    }
    let mut start = runs[last].start;
    for run in runs[..last].iter().rev() {
        if chars(text, run.end, start) > GAP {
            break;
        }
        if run.line(text) {
            start = run.start;
        }
    }
    let mut words = runs.iter().filter(|r| r.end <= start && r.wordy(text));
    match (words.next(), words.next()) {
        (Some(first), None) if first.mixed(text) && chars(text, edge, start) <= LAST => {
            Some(first.start)
        }
        _ => Some(start),
    }
}

fn chars(text: &str, from: usize, to: usize) -> usize {
    text[from..to].chars().count()
}
