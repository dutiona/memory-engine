//! A ticket of the caller's project, named in a text (#1411, ADR-0020 as amended): `#1234`,
//! `issue 1234`, `owner/repo#1234` when it is this project's, or its URL. One function reads
//! the query and every stored text, so "names the ticket" means the same on both sides.

use std::cmp::Ordering;
use std::ops::Range;

use memory_engine::types::{Fact, MemoryKind, PromptHit, Timestamp};

use super::passage::FUNCTION_WORDS;
use super::recall::words;
use crate::project::ProjectKey;

/// What may stand before a bare `#`, beside whitespace and the start of the text.
const OPENING: &[char] = &['(', '[', '{', '<', '"', '\'', ','];
/// What may follow a URL's number, beside `/`, `#`, `?` and the end of the text.
const CLOSING: &[char] = &['.', ',', ';', ':', ')', ']', '>', '"', '\''];
/// The words that announce a ticket's number.
const KEYWORDS: [&str; 5] = ["issue", "ticket", "pr", "mr", "pull request"];

/// The numbers of the tickets of `own` that `text` names, in the order they stand.
///
/// A reference to another repository is not this project's, and a bare number is no reference.
pub(super) fn tickets<'a>(text: &'a str, own: &ProjectKey) -> Vec<&'a str> {
    references(text, own)
        .into_iter()
        .map(|(_, number)| number)
        .collect()
}

/// Each reference of `text` to a ticket of `own`: the bytes it takes, from its first character
/// (the `#`, the keyword, the owner, the address) to its number, or to the end of its address,
/// and the number.
fn references<'a>(text: &'a str, own: &ProjectKey) -> Vec<(Range<usize>, &'a str)> {
    let key = own.as_str().trim_end_matches('/');
    let bytes = text.as_bytes();
    let mut found = Vec::new();
    let mut at = 0;
    while at < bytes.len() {
        if !bytes[at].is_ascii_digit() {
            at += 1;
            continue;
        }
        let start = at;
        while at < bytes.len() && bytes[at].is_ascii_digit() {
            at += 1;
        }
        // A run of ASCII digits starts and ends on a character boundary.
        let (before, number, after) = (&text[..start], &text[start..at], &text[at..]);
        let goes_on = after
            .chars()
            .next()
            .is_some_and(|c| c.is_alphanumeric() || c == '_');
        if number.starts_with('0') || goes_on {
            continue;
        }
        if let Some(from) = begins(before, key) {
            found.push((from..at, number));
        } else if let Some(from) = url(before, after, key) {
            // What the address holds after the number (`/files`, `#…`, `?…`) is the reference's
            // too, up to whitespace or a mark that closes it; a word after such a mark is not.
            let closes = |c: char| {
                c.is_whitespace() || matches!(c, ',' | ';' | ')' | ']' | '>' | '"' | '\'')
            };
            let rest = if after.starts_with(['/', '#', '?']) {
                after.find(closes).unwrap_or(after.len())
            } else {
                0
            };
            found.push((from..at + rest, number));
        }
    }
    found
}

/// Where the reference whose number follows `before` begins, when a `#`, a keyword or the
/// project's own `<owner>/<repo>` makes that number a ticket of the project `key`.
fn begins(before: &str, key: &str) -> Option<usize> {
    if let Some(left) = before.strip_suffix('#') {
        if at_a_boundary(left) {
            // `issue #1234`: the keyword before a bare reference is part of it.
            return keyword(left.trim_end()).or(Some(left.len()));
        }
        if let Some(repository) = qualified(left) {
            return last_two(key)
                .is_some_and(|own| own.eq_ignore_ascii_case(repository))
                .then(|| left.len() - repository.len());
        }
        // `PR#1234`
        return keyword(left);
    }
    // `PR 1234`: a keyword, then whitespace.
    let word = before.trim_end();
    (word.len() < before.len()).then(|| keyword(word)).flatten()
}

/// The start of the text, whitespace or an opening mark: where a reference may begin.
fn at_a_boundary(left: &str) -> bool {
    left.chars()
        .next_back()
        .is_none_or(|c| c.is_whitespace() || OPENING.contains(&c))
}

/// `<owner>/<repo>` at the end of `left`, when it begins at a boundary.
fn qualified(left: &str) -> Option<&str> {
    let segment = |c: char| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-');
    let owner_end = left.trim_end_matches(segment).strip_suffix('/')?;
    let repo = &left[owner_end.len() + 1..];
    let start = owner_end.trim_end_matches(segment);
    let owner = &owner_end[start.len()..];
    (!owner.is_empty() && !repo.is_empty() && at_a_boundary(start)).then(|| &left[start.len()..])
}

/// The last two segments of a project's key: its `<owner>/<repo>`.
fn last_two(key: &str) -> Option<&str> {
    let repo = key.rfind('/')?;
    let owner = key[..repo].rfind('/').map_or(0, |slash| slash + 1);
    Some(&key[owner..])
}

/// Where the keyword that ends `word` begins, when it is a whole word.
fn keyword(word: &str) -> Option<usize> {
    KEYWORDS.iter().find_map(|keyword| {
        let start = word.len().checked_sub(keyword.len())?;
        (word.is_char_boundary(start)
            && word[start..].eq_ignore_ascii_case(keyword)
            && !word[..start]
                .chars()
                .next_back()
                .is_some_and(char::is_alphanumeric))
        .then_some(start)
    })
}

/// Where the address begins, when `://<host>[:port]/<path>/issues/` or `/pull/` stands before
/// the number, `<host>/<path>` being the project's key, and nothing after the number makes it
/// another address.
fn url(before: &str, after: &str, key: &str) -> Option<usize> {
    let ends = after
        .chars()
        .next()
        .is_none_or(|c| matches!(c, '/' | '#' | '?') || CLOSING.contains(&c));
    let whole = before
        .strip_suffix("/issues/")
        .or_else(|| before.strip_suffix("/pull/"))?;
    let address = whole.rsplit(char::is_whitespace).next().unwrap_or(whole);
    let (scheme, rest) = address.split_once("://")?;
    // The address begins at its scheme: `[text](https://…)` has a word before it.
    let scheme = scheme.len()
        - scheme
            .trim_end_matches(|c: char| c.is_ascii_alphanumeric() || matches!(c, '+' | '.' | '-'))
            .len();
    let (host, path) = rest.split_once('/')?;
    let host = match host.rsplit_once(':') {
        Some((name, port)) if !port.is_empty() && port.bytes().all(|b| b.is_ascii_digit()) => name,
        _ => host,
    };
    let path = path.strip_suffix("/-").unwrap_or(path);
    let (own_host, own_path) = key.split_once('/')?;
    (ends
        && !host.is_empty()
        && host.eq_ignore_ascii_case(own_host)
        && path.eq_ignore_ascii_case(own_path))
    .then(|| whole.len() - rest.len() - "://".len() - scheme)
}

/// Whether `query` says more than its references: a word that is no part of one and no function
/// word. Such a query keeps half of its places for what the search ranks.
pub(super) fn has_other_words(query: &str, own: &ProjectKey) -> bool {
    let mut rest = String::with_capacity(query.len());
    let mut at = 0;
    for (taken, _) in references(query, own) {
        rest.push_str(&query[at.min(taken.start)..taken.start]);
        rest.push(' ');
        at = at.max(taken.end);
    }
    rest.push_str(&query[at..]);
    words(&rest).any(|word| !FUNCTION_WORDS.contains(&word.as_str()))
}

/// What the order of the texts that name an asked ticket reads of one of them (ADR-0020, the
/// #1411 amendment). Fixed steps and no threshold: see [`Standing::cmp_lead`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Standing {
    /// How many of the asked tickets the text names.
    named: usize,
    /// Its place in today's search, for a query with other words; `None` when unranked.
    today: Option<usize>,
    /// Kept on purpose, then a session's final message or an imported note, then a compaction
    /// summary.
    kind: u8,
    /// Its distinct words, and the distinct tickets it names: a one-line status and a roll-up
    /// of eight tickets say less about this one than a text that is about it.
    words: usize,
    tickets: usize,
    date: Timestamp,
    id: i64,
}

impl Standing {
    /// The standing of `fact` for the tickets `asked`, `today` being its place in today's search
    /// when the query has other words. `None` when it names none of them.
    pub(super) fn of(
        fact: &Fact,
        asked: &[String],
        own: &ProjectKey,
        today: Option<usize>,
    ) -> Option<Self> {
        let content = &fact.content;
        let of_a_session = fact
            .metadata
            .get("session_id")
            .is_some_and(|id| !id.is_null());
        let kind = match MemoryKind::of(fact) {
            MemoryKind::Remembered if !of_a_session => 0,
            MemoryKind::CompactionSummary => 2,
            _ => 1,
        };
        let date = fact.t_valid.unwrap_or(fact.t_created);
        Self::read(content, asked, own, today, (kind, date, fact.id))
    }

    /// The standing of a past prompt. A prompt has no kind: each is a person's or a program's
    /// request.
    pub(super) fn of_prompt(
        hit: &PromptHit,
        asked: &[String],
        own: &ProjectKey,
        today: Option<usize>,
    ) -> Option<Self> {
        Self::read(&hit.content, asked, own, today, (0, hit.at, hit.event_id))
    }

    fn read(
        content: &str,
        asked: &[String],
        own: &ProjectKey,
        today: Option<usize>,
        (kind, date, id): (u8, Timestamp, i64),
    ) -> Option<Self> {
        let mut all = tickets(content, own);
        all.sort_unstable();
        all.dedup();
        let named = asked
            .iter()
            .filter(|number| all.contains(&number.as_str()))
            .count();
        (named > 0).then(|| Self {
            named,
            today,
            kind,
            words: words(content).count(),
            tickets: all.len(),
            date,
            id,
        })
    }

    /// `Less` when `self` leads `other`.
    pub(super) fn cmp_lead(&self, other: &Self) -> Ordering {
        let place = |standing: &Self| standing.today.unwrap_or(usize::MAX);
        other
            .named
            .cmp(&self.named)
            .then(place(self).cmp(&place(other)))
            .then(self.kind.cmp(&other.kind))
            // words / tickets, the larger first, without a division.
            .then((other.words * self.tickets).cmp(&(self.words * other.tickets)))
            .then(other.date.cmp(&self.date))
            .then(other.id.cmp(&self.id))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn own() -> ProjectKey {
        ProjectKey::new("example.com/example/proj").unwrap()
    }

    #[test]
    fn a_reference_to_the_projects_ticket_is_recognised() {
        for text in [
            "see #1234.",
            "(#1234)",
            "PR 1234",
            "PR#1234",
            "Pull request 1234",
            "issue #1234",
            "example/proj#1234",
            "Example/Proj#1234",
            "https://example.com/example/proj/issues/1234",
            "https://example.com:8443/example/proj/pull/1234/files",
            "(see https://example.com/example/proj/issues/1234).",
        ] {
            assert_eq!(tickets(text, &own()), ["1234"], "{text}");
        }
    }

    #[test]
    fn anything_else_is_no_reference() {
        for text in [
            "1234",
            "#12345",
            "#1234a",
            "#01234",
            "&#1234;",
            "abc#1234",
            "_#1234_",
            "1234 ms",
            "port 1234",
            "tissue 1234",
            "v1234",
            "proj#1234",
            "other/proj#1234",
            "other/repo#1234",
            "https://example.com/other/proj/issues/1234",
            "https://example.com/example/proj#1234",
            "issue-1234",
            "GH-1234",
        ] {
            assert!(!tickets(text, &own()).contains(&"1234"), "{text}");
        }
    }

    #[test]
    fn every_ticket_named_is_given_in_order() {
        let text = "PR 77 closes #1234 (see example/proj#9, not other/proj#5)";
        assert_eq!(tickets(text, &own()), ["77", "1234", "9"]);
    }

    /// A memory of the project: its ID, its text, its `capture` marker and its session.
    fn memory(id: i64, content: &str, capture: Option<&str>, session: Option<&str>) -> Fact {
        use memory_engine::types::{FactType, NewFact};
        let mut new = NewFact::builder(content, Vec::new(), FactType::Semantic)
            .scope_id(1)
            .build();
        new.metadata = serde_json::json!({ "capture": capture, "session_id": session });
        let mut fact = Fact::from_new_for_arbiter(&new);
        fact.id = id;
        fact
    }

    fn standing(fact: &Fact, asked: &[&str], today: Option<usize>) -> Standing {
        let asked: Vec<String> = asked.iter().map(|&n| n.to_owned()).collect();
        Standing::of(fact, &asked, &own(), today).unwrap()
    }

    /// One pair for each step of the order: the first leads the second.
    #[test]
    fn the_order_of_the_leading_texts() {
        let leads = |first: &Standing, second: &Standing| {
            assert_eq!(
                first.cmp_lead(second),
                Ordering::Less,
                "{first:?} {second:?}"
            );
            assert_eq!(second.cmp_lead(first), Ordering::Greater);
        };
        let kept = memory(1, "ruling on #1234 and #77", None, None);
        let said = memory(
            2,
            "we chose the old format for #1234",
            Some("final_message"),
            Some("s"),
        );
        // The asked tickets it names.
        leads(
            &standing(&kept, &["1234", "77"], None),
            &standing(&said, &["1234", "77"], None),
        );
        // Ranked by today's search before unranked, then today's rank.
        leads(
            &standing(&said, &["1234"], Some(7)),
            &standing(&kept, &["1234"], None),
        );
        leads(
            &standing(&said, &["1234"], Some(2)),
            &standing(&kept, &["1234"], Some(3)),
        );
        // Its kind: kept on purpose, a final message or an imported note, a compaction summary.
        let imported = memory(
            3,
            "a longer imported note about #1234 and its story",
            None,
            Some("s"),
        );
        let summary = memory(
            4,
            "a much longer summary that also names #1234 somewhere",
            Some("compaction_summary"),
            Some("s"),
        );
        leads(
            &standing(&kept, &["1234"], None),
            &standing(&imported, &["1234"], None),
        );
        leads(
            &standing(&imported, &["1234"], None),
            &standing(&summary, &["1234"], None),
        );
        // Its distinct words for each ticket it names.
        let status = memory(5, "#1234 done", Some("final_message"), Some("s"));
        let roll_up = memory(
            6,
            "one two three four #1234 #2 #3 #4 #5",
            Some("final_message"),
            Some("s"),
        );
        leads(
            &standing(&said, &["1234"], None),
            &standing(&status, &["1234"], None),
        );
        leads(
            &standing(&said, &["1234"], None),
            &standing(&roll_up, &["1234"], None),
        );
        // The newest, then the highest ID.
        let mut older = memory(
            7,
            "we chose the old format for #1234",
            Some("final_message"),
            Some("s"),
        );
        older.t_valid = None;
        older.t_created = Timestamp::from_ymd_hms(2020, 1, 1, 0, 0, 0).unwrap();
        leads(
            &standing(&said, &["1234"], None),
            &standing(&older, &["1234"], None),
        );
        let mut twin = said.clone();
        twin.id = 9;
        leads(
            &standing(&twin, &["1234"], None),
            &standing(&said, &["1234"], None),
        );
        // A text that names none of the asked tickets has no standing.
        assert!(Standing::of(&status, &["77".to_owned()], &own(), None).is_none());
    }

    #[test]
    fn a_query_says_more_than_its_references_or_not() {
        for alone in [
            "#1234",
            "issue #1234",
            "what about PR 1234?",
            "the pull request 1234",
            "pull request#1234",
            "(https://example.com/example/proj/issues/1234).",
            "https://example.com/example/proj/issues/1234#comment",
            "https://example.com/example/proj/pull/1234/files",
            "PR #1234",
            "example/proj#1234 and #77",
            "https://example.com/example/proj/issues/1234",
        ] {
            assert!(!has_other_words(alone, &own()), "{alone}");
        }
        for more in [
            "why does the kestrel nest, see #1234",
            "#1234 migration",
            "#1234,migration",
            "migration,#1234",
            "(the migration: #1234)",
            "what is the request in #1234",
            "#1234:migration",
            "https://example.com/example/proj/issues/1234,migration",
            "[migration](https://example.com/example/proj/issues/1234)",
            "https://example.com/example/proj/pull/1234/files) migration",
            "#1234-migration",
            "is #1234/migration done?",
            "the pull of #1234",
            "other/proj#1234",
        ] {
            assert!(has_other_words(more, &own()), "{more}");
        }
    }
}
