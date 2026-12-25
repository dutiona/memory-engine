//! Which bytes of a memory a `recall` answer shows (ADR-0020 §8).

use std::collections::HashMap;
use std::ops::Range;

use rusqlite::Connection;

use super::recall::{fts_terms, words};

/// The character boundary of `text` at or below `at`.
pub fn floor(text: &str, at: usize) -> usize {
    (0..=at.min(text.len()))
        .rfind(|&i| text.is_char_boundary(i))
        .unwrap_or(0)
}

/// English words too common to place a passage: they are everywhere in a long text.
const FUNCTION_WORDS: &[&str] = &[
    "a", "about", "an", "and", "are", "as", "at", "be", "been", "but", "by", "can", "could", "did",
    "do", "does", "for", "from", "had", "has", "have", "how", "i", "if", "in", "is", "it", "its",
    "my", "not", "of", "on", "or", "our", "s", "should", "so", "t", "than", "that", "the", "their",
    "then", "there", "these", "they", "this", "those", "to", "was", "we", "were", "what", "when",
    "where", "which", "who", "why", "will", "with", "would", "you", "your",
];

/// The text is indexed in rows of about this size: `highlight()` copies its whole output again at
/// every hit, so one row of a long text with many hits costs their product.
const ROW_BYTES: usize = 16 * 1024;

/// The part of `text`, at most `max` bytes, that holds the most of the query's words: the whole
/// text when it fits, its start when it holds none of them.
pub fn passage(text: &str, query: &str, max: usize) -> Range<usize> {
    if text.len() <= max {
        return 0..text.len();
    }
    let hits = hits(text, query).unwrap_or_else(|e| {
        tracing::warn!("a recall result shows the start of its memory, its passage unknown: {e}");
        Vec::new()
    });
    let Some(span) = densest(&hits, max) else {
        return 0..floor(text, max);
    };
    let slack = max.saturating_sub(span.len());
    let start = span.start.saturating_sub(slack / 2).min(text.len() - max);
    // Up to a character, so that the part never passes `max`; a hit starts on one.
    let start = (start..text.len())
        .find(|&i| text.is_char_boundary(i))
        .unwrap_or(text.len());
    start..floor(text, start + max)
}

/// A word of the text that the query matches.
struct Hit {
    bytes: Range<usize>,
    stem: String,
}

/// The words of `text` that `query` matches in full-text search, in text order.
///
/// `SQLite` finds them, with the tokenizer of the store's `facts_fts`, so case, accents and stems
/// fold as they did when the search found the memory. `highlight()` gives the places and an
/// `fts5vocab` table the stems, both in text order. The two differ in number when `unicode61`
/// splits a query word in two, a phrase then: no hit is reported.
fn hits(text: &str, query: &str) -> rusqlite::Result<Vec<Hit>> {
    let query = words(query)
        .filter(|word| !FUNCTION_WORDS.contains(&word.as_str()))
        .collect::<Vec<_>>()
        .join(" ");
    // Two private-use characters the text does not hold mark a hit's two ends.
    let mut marks = ('\u{E000}'..='\u{F8FF}').filter(|&mark| !text.contains(mark));
    let (Some(terms), Some(open), Some(close)) = (fts_terms(&query), marks.next(), marks.next())
    else {
        return Ok(Vec::new());
    };
    let conn = Connection::open_in_memory()?;
    conn.execute_batch(
        "CREATE VIRTUAL TABLE body USING fts5(content, tokenize='porter unicode61');
         CREATE VIRTUAL TABLE vocab USING fts5vocab(body, instance);",
    )?;
    let rows = rows(text);
    {
        let mut insert = conn.prepare("INSERT INTO body(content) VALUES (?1)")?;
        for row in &rows {
            // `highlight()` stops at a NUL, which separates words as a space does.
            insert.execute([text[row.clone()].replace('\0', " ")])?;
        }
        insert.execute([&query])?;
    }
    let query_row = conn.last_insert_rowid();
    let mut places = Vec::new();
    let mut marked = conn.prepare(
        "SELECT rowid, highlight(body, 0, ?1, ?2) FROM body
         WHERE body MATCH ?3 AND rowid < ?4 ORDER BY rowid",
    )?;
    let mut marked = marked.query((open.to_string(), close.to_string(), terms, query_row))?;
    while let Some(row) = marked.next()? {
        let (rowid, marked): (u32, String) = (row.get(0)?, row.get(1)?);
        let mut pieces = marked.split([open, close]).map(str::len);
        let mut at = rows[rowid as usize - 1].start + pieces.next().unwrap_or(0);
        while let (Some(hit), Some(gap)) = (pieces.next(), pieces.next()) {
            places.push(at..at + hit);
            at += hit + gap;
        }
    }
    let stems = conn
        .prepare(
            "SELECT term FROM vocab
             WHERE doc < ?1 AND term IN (SELECT term FROM vocab WHERE doc = ?1)
             ORDER BY doc, offset",
        )?
        .query_map([query_row], |row| row.get(0))?
        .collect::<rusqlite::Result<Vec<String>>>()?;
    if places.len() != stems.len() {
        return Ok(Vec::new());
    }
    Ok(places
        .into_iter()
        .zip(stems)
        .map(|(bytes, stem)| Hit { bytes, stem })
        .collect())
}

/// `text` in consecutive rows of at most [`ROW_BYTES`], cut before a whitespace where one is.
fn rows(text: &str) -> Vec<Range<usize>> {
    let mut rows = Vec::new();
    let mut start = 0;
    while start < text.len() {
        let mut end = floor(text, start + ROW_BYTES);
        if end < text.len() {
            let space = text[start..end].rfind(char::is_whitespace);
            end = space.filter(|&i| i > 0).map_or(end, |i| start + i);
        }
        rows.push(start..end);
        start = end;
    }
    rows
}

/// The first span of at most `max` bytes over the most distinct stems (or one longer hit alone).
fn densest(hits: &[Hit], max: usize) -> Option<Range<usize>> {
    let mut inside: HashMap<&str, usize> = HashMap::new();
    let mut best: Option<(usize, Range<usize>)> = None;
    let mut first = 0;
    for (last, hit) in hits.iter().enumerate() {
        *inside.entry(&hit.stem).or_default() += 1;
        while first < last && hit.bytes.end - hits[first].bytes.start > max {
            let stem = hits[first].stem.as_str();
            if let Some(count) = inside.get_mut(stem) {
                *count -= 1;
                if *count == 0 {
                    inside.remove(stem);
                }
            }
            first += 1;
        }
        if best.as_ref().is_none_or(|(most, _)| inside.len() > *most) {
            best = Some((inside.len(), hits[first].bytes.start..hit.bytes.end));
        }
    }
    best.map(|(_, span)| span)
}

#[cfg(test)]
mod tests {
    use super::*;

    const MAX: usize = 3_000;

    fn shown<'a>(text: &'a str, query: &str) -> &'a str {
        let range = passage(text, query, MAX);
        assert!(range.len() <= MAX, "{range:?}");
        &text[range]
    }

    /// `len` bytes of words no query here holds.
    fn filler(len: usize) -> String {
        "lorem ipsum ".repeat(len.div_ceil(12))[..len].to_owned()
    }

    fn hit_words<'a>(text: &'a str, query: &str) -> Vec<(&'a str, String)> {
        hits(text, query)
            .unwrap()
            .into_iter()
            .map(|hit| (&text[hit.bytes], hit.stem))
            .collect()
    }

    #[test]
    fn floor_is_the_boundary_at_or_below() {
        let text = "aé🦀";
        assert_eq!(
            (0..=9).map(|at| floor(text, at)).collect::<Vec<_>>(),
            [0, 1, 1, 3, 3, 3, 3, 7, 7, 7]
        );
    }

    /// The hits are what the store's full-text index would match: stems, case and accents folded.
    #[test]
    fn the_hits_are_the_full_text_indexes() {
        assert_eq!(
            hit_words("Été: a story, stored; Storing the STORE", "ete store"),
            [
                ("Été", "et".to_owned()),
                ("stored", "store".to_owned()),
                ("Storing", "store".to_owned()),
                ("STORE", "store".to_owned()),
            ]
        );
    }

    #[test]
    fn a_stray_function_word_does_not_win() {
        let text = format!(
            "what does the {}{}",
            filler(40_000),
            "kestrel lorem ".repeat(20)
        );
        assert!(shown(&text, "what does the kestrel eat").contains("kestrel"));
    }

    /// "lock" comes many times and far away; the two words together come once, and each hit has to
    /// carry its own stem for their window to win.
    #[test]
    fn more_distinct_words_beat_more_repeats() {
        let text = format!(
            "{}{}{}lock beside the store, found{}{}",
            "lock ".repeat(50),
            filler(8_000),
            "locks locked ".repeat(20),
            filler(8_000),
            "store ".repeat(50),
        );
        assert!(shown(&text, "lock store").contains("lock beside the store, found"));
    }

    #[test]
    fn the_earliest_of_two_equal_passages_wins() {
        let text = format!("{0}lock store first{0}lock store second{0}", filler(5_000));
        let shown = shown(&text, "store lock");
        assert!(shown.contains("first") && !shown.contains("second"));
    }

    #[test]
    fn no_word_found_shows_the_start() {
        let text = format!("start {}", filler(9_000));
        for query in ["kestrel", "what does the", "?!", ""] {
            assert_eq!(passage(&text, query, MAX), 0..MAX, "{query:?}");
        }
    }

    /// U+0345 is alphanumeric to Rust and a separator to `unicode61`, so the quoted query word is
    /// a phrase of two terms: one mark for two stems.
    #[test]
    fn a_query_word_the_index_splits_shows_the_start() {
        let text = format!("{}kestrel nest", filler(9_000));
        assert!(!hits(&text, "kestrel nest").unwrap().is_empty());
        assert_eq!(passage(&text, "kestrel\u{345}nest", MAX), 0..MAX);
    }

    /// A text of several index rows: every hit is found, at its own place.
    #[test]
    fn a_long_text_keeps_every_hit_in_place() {
        let text = format!("é{}", " stored kestrels éé".repeat(5_000));
        assert!(rows(&text).len() > 5);
        let found = hit_words(&text, "store kestrel");
        assert_eq!(found.len(), 10_000);
        for pair in found.chunks(2) {
            assert_eq!(
                pair,
                [
                    ("stored", "store".to_owned()),
                    ("kestrels", "kestrel".to_owned())
                ]
            );
        }
        // No whitespace to cut at, over more than one row.
        assert_eq!(rows(&"é".repeat(ROW_BYTES)).len(), 2);
    }

    #[test]
    fn a_nul_does_not_shift_the_hits() {
        assert_eq!(
            hit_words("a lock\0b, store", "lock store"),
            [("lock", "lock".to_owned()), ("store", "store".to_owned())]
        );
    }

    #[test]
    fn every_cut_falls_on_a_character_within_the_cap() {
        for shift in 0..8 {
            let pad = "x".repeat(shift);
            for text in [
                format!(
                    "{pad} {}kestrel {}",
                    "é🦀 ".repeat(2_000),
                    "é🦀 ".repeat(2_000)
                ),
                format!("{pad} kestrel {}", "é🦀 ".repeat(2_000)),
                format!("{pad} {}kestrel", "é🦀 ".repeat(2_000)),
            ] {
                assert!(shown(&text, "kestrel").contains("kestrel"), "{shift}");
            }
        }
        // One word longer than the cap is cut.
        let word = "é".repeat(4_000);
        let text = format!("{} {word} {}", filler(5_000), filler(5_000));
        let shown = shown(&text, &word);
        assert!(shown.starts_with('é') && word.starts_with(shown), "{shown}");
    }

    #[test]
    fn a_text_within_the_cap_is_shown_whole() {
        assert_eq!(passage("a kestrel", "kestrel", 9), 0..9);
    }

    /// The figures the PR quotes: `cargo test --release ... cost -- --ignored --nocapture`.
    #[test]
    #[ignore = "a measurement, not a check"]
    fn cost_of_a_passage_by_size() {
        for size in [94_000, 1 << 20, 16 << 20] {
            let words = [
                "alpha", "bravo", "store", "delta", "locked", "golf", "hotel",
            ];
            let text: String = (0..)
                .map(|i: usize| words[i.wrapping_mul(2_654_435_761) % 7])
                .flat_map(|word| [word, " "])
                .scan(0, |len, piece| {
                    *len += piece.len();
                    (*len <= size).then_some(piece)
                })
                .collect();
            let start = std::time::Instant::now();
            let found = hits(&text, "where is the store lock file").unwrap().len();
            println!("{size} bytes: {found} hits, {:?}", start.elapsed());
        }
    }
}
