//! Which prompts of a session become searchable (#1339, decision 2): one rule for live capture,
//! imports and the first pass over stored events.

/// Why a prompt is not kept.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NotKept {
    /// Nothing but whitespace.
    Empty,
    /// It opens with an HTML comment (`<!--`): a template wrote it.
    Comment,
    /// It opens with a markup tag: a harness or another agent wrote it.
    Markup,
    /// It opens with the sentence a harness writes when a session goes on after its context ran
    /// out ([`CONTINUATION_MARKER`]): the harness's summary, not a prompt of the person.
    Continuation,
    /// Fewer than [`MIN_WORDS`] distinct words of the user's own.
    TooShort,
}

impl NotKept {
    /// A stable label for counts.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Empty => "empty",
            Self::Comment => "comment",
            Self::Markup => "markup",
            Self::Continuation => "continuation",
            Self::TooShort => "too_short",
        }
    }
}

/// What the first pass over the stored prompts found (#1352): counts only, never a text.
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize)]
pub struct IndexReport {
    /// Whether nothing was written.
    pub dry_run: bool,
    /// The stored events walked: a main agent's prompts that had no row.
    pub events: usize,
    /// The prompts kept, or in a dry run those that would be.
    pub kept: usize,
    /// The events not kept, by reason: a [`NotKept`] label, `blocked` (a forget or an erasure
    /// blocks the text), `no_text`, `malformed` (the payload is no JSON), `root_scope`, or
    /// `incomplete` (no machine or no session).
    pub skipped: std::collections::BTreeMap<String, usize>,
    /// The texts, after redaction, by how they open: `plain`, `comment`, `command`, `tag <name>`
    /// for a tag a harness writes, `tag ide`, or `tag other`. Counted for the events that have a
    /// text, a project, a machine and a session.
    pub openings: std::collections::BTreeMap<String, usize>,
    /// The same texts by size in bytes: `under 20`, `under 200`, `under 2000`, `under 8000`,
    /// `8000 or more`.
    pub sizes: std::collections::BTreeMap<String, usize>,
    /// The events by where they came from.
    pub sources: std::collections::BTreeMap<String, usize>,
    /// The bytes of the texts kept.
    pub bytes: usize,
    /// The blocks that name no memory: a forget or an erasure of a prompt leaves one, and so
    /// does a forgotten memory once it is erased.
    pub blocks: usize,
    /// Those of them that match no kept prompt and no stored prompt event, under today's
    /// redaction or the event's own. One may be a prompt's block made under older rules, which
    /// then hides it no longer: look before a run that writes. Zero is no proof: a block is
    /// matched by any prompt of its text, not only by the one it was made for.
    pub unmatched_blocks: usize,
}

/// The tags a harness or a tool writes at the start of a prompt: the only names a report shows.
const KNOWN_TAGS: [&str; 8] = [
    "agent-message",
    "cross-session-message",
    "task-notification",
    "system-reminder",
    "command-name",
    "command-message",
    "local-command-stdout",
    "pasted_content",
];

/// How a text opens, for [`IndexReport::openings`]: a label from a fixed list, never the text.
/// A tag outside [`KNOWN_TAGS`] is `tag other`, an editor's block `tag ide`: a name that a person
/// typed after a `<` stays out of the report.
fn opening(text: &str) -> String {
    let text = text.trim_start();
    if text.starts_with("<!--") {
        "comment".to_owned()
    } else if let Some(name) = tag_name(text) {
        if KNOWN_TAGS.contains(&name) {
            format!("tag {name}")
        } else if name.starts_with("ide_") {
            "tag ide".to_owned()
        } else {
            "tag other".to_owned()
        }
    } else if text.starts_with('/') {
        "command".to_owned()
    } else {
        "plain".to_owned()
    }
}

const fn size(bytes: usize) -> &'static str {
    match bytes {
        0..20 => "under 20",
        20..200 => "under 200",
        200..2_000 => "under 2000",
        2_000..8_000 => "under 8000",
        _ => "8000 or more",
    }
}

impl super::MemoryEngine {
    /// Keep the prompts the store already holds as events (#1352), once: every main agent's
    /// prompt event that has no row, under the rule of [`searchable`], in batches of
    /// [`INDEX_BATCH`].
    ///
    /// Each text is redacted again with today's rules and this engine's author denylist. A
    /// text that a forget or an erasure blocks is left out, whether the block names the text as
    /// it is kept today or as the event's stored text gave it. An event with a malformed payload,
    /// no text, no machine, no session or the root scope is counted and skipped. A run that
    /// stops continues when it is run again, since the rows are its record, and a second run
    /// adds nothing. A `dry_run` counts the same and writes nothing.
    ///
    /// # Errors
    ///
    /// `MemoryError::ReadOnly` on a read-only engine, `MemoryError::Storage` on a backend
    /// failure, and the redaction's error when a text cannot be redacted.
    ///
    /// # Examples
    ///
    /// ```
    /// # tokio::runtime::Runtime::new().unwrap().block_on(async {
    /// let engine = memory_engine::MemoryEngine::builder(4).build().unwrap();
    /// let report = engine.index_stored_prompts(true).await.unwrap();
    /// assert_eq!((report.events, report.kept), (0, 0));
    /// # });
    /// ```
    pub async fn index_stored_prompts(&self, dry_run: bool) -> crate::error::Result<IndexReport> {
        use crate::types::{NewPrompt, Timestamp};
        self.ensure_open()?;
        self.ensure_writable()?;
        let denylist = self.denylist().unwrap_or_default();
        let now = Timestamp::now();
        let mut report = IndexReport {
            dry_run,
            ..IndexReport::default()
        };
        let skip = |report: &mut IndexReport, reason: &str| {
            *report.skipped.entry(reason.to_owned()).or_default() += 1;
        };
        // Every text a block could name: as kept today, and as the stored event gave it.
        let mut texts: Vec<String> = Vec::new();
        let mut after = 0;
        loop {
            let batch = self.storage.stored_prompts(after, INDEX_BATCH).await?;
            let Some(last) = batch.last() else {
                break;
            };
            after = last.event_id;
            let mut keep = Vec::new();
            for event in batch {
                report.events += 1;
                *report.sources.entry(event.source).or_default() += 1;
                if event.malformed {
                    skip(&mut report, "malformed");
                    continue;
                }
                let Some(text) = event.text else {
                    skip(&mut report, "no_text");
                    continue;
                };
                if event.scope_id == 1 {
                    skip(&mut report, "root_scope");
                    continue;
                }
                let (Some(machine), Some(session_id)) = (event.machine, event.session_id) else {
                    skip(&mut report, "incomplete");
                    continue;
                };
                // Counted from the redacted text: nothing of the stored one reaches the report.
                let (redacted, _) = crate::redact::scrub_with(&text, denylist)?;
                *report.openings.entry(opening(&redacted)).or_default() += 1;
                *report
                    .sizes
                    .entry(size(redacted.len()).to_owned())
                    .or_default() += 1;
                // What a forget or an erasure made before today's rules would name.
                let earlier = searchable(&text).ok();
                texts.extend(earlier.clone());
                match searchable(&redacted) {
                    Err(why) => skip(&mut report, why.as_str()),
                    Ok(kept) => {
                        let earlier_text = earlier.filter(|earlier| *earlier != kept);
                        texts.push(kept.clone());
                        keep.push(NewPrompt {
                            event_id: event.event_id,
                            scope_id: event.scope_id,
                            machine,
                            session_id,
                            at: event.at,
                            text: kept,
                            earlier_text,
                        });
                    }
                }
            }
            let added = self.storage.add_prompts(&keep, now, dry_run).await?;
            report.kept += added.added;
            report.bytes += added.bytes;
            if added.blocked > 0 {
                *report.skipped.entry("blocked".to_owned()).or_default() += added.blocked;
            }
        }
        (report.blocks, report.unmatched_blocks) =
            self.storage.unmatched_prompt_blocks(&texts).await?;
        Ok(report)
    }
}

/// The events one transaction of [`MemoryEngine::index_stored_prompts`](super::MemoryEngine::index_stored_prompts) takes.
pub const INDEX_BATCH: usize = 1_000;

/// How Claude Code opens the message it writes itself when a session goes on after its context
/// ran out (#1394).
///
/// Its spelling is the harness's own, pinned by `a_harness_continuation_summary_is_not_kept`.
/// The live hooks never deliver that message as a prompt, and today's importer reads it as a
/// compaction; events of an older import hold it as a prompt.
pub const CONTINUATION_MARKER: &str =
    "This session is being continued from a previous conversation that ran out of context";

/// The distinct words below which a prompt says nothing alone ("yes", "2. ok"): the floor of a
/// final message in the session-start block.
pub const MIN_WORDS: usize = 4;
/// The bytes above which a prompt is shortened to its two ends.
pub const MAX_BYTES: usize = 8_000;
/// What replaces a pasted or editor block.
pub const LEFT_OUT: &str = "[pasted text left out]";

const END_BYTES: usize = MAX_BYTES / 2;
const PLACEHOLDER: &str = "[REDACTED:";

#[cfg(test)]
thread_local! {
    /// The bytes the scans below read, so a test can tell a pass from a rescan.
    static SCANNED: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// Count a scan that read `hay` up to `at`, or whole: nothing outside tests.
#[cfg_attr(not(test), expect(unused_variables, clippy::missing_const_for_fn))]
fn scanned(hay: &str, at: Option<usize>) -> Option<usize> {
    #[cfg(test)]
    SCANNED.with(|n| n.set(n.get() + at.unwrap_or(hay.len()) + 1));
    at
}

/// `hay.find(pattern)`. Every scan of a prompt's text goes through here or through
/// [`find_char`]: in tests they count the bytes read, which is how
/// `the_work_grows_with_the_length` holds the rule to one pass.
fn find(hay: &str, pattern: &str) -> Option<usize> {
    scanned(hay, hay.find(pattern))
}

/// The first character of `hay` that `is` accepts, counted as [`find`] is.
fn find_char(hay: &str, is: impl Fn(char) -> bool) -> Option<usize> {
    scanned(hay, hay.find(is))
}

/// The name of the tag that opens `text`: the run of ASCII alphanumerics, `_` and `-` after a `<`
/// that an ASCII letter follows.
fn tag_name(text: &str) -> Option<&str> {
    let rest = text.strip_prefix('<')?;
    rest.starts_with(|c: char| c.is_ascii_alphabetic())
        .then(|| {
            let end = find_char(rest, |c| {
                !(c.is_ascii_alphanumeric() || c == '_' || c == '-')
            })
            .unwrap_or(rest.len());
            &rest[..end]
        })
}

/// Whether `name` opens a block the editor or a paste put around the user's words.
fn is_block(name: &str) -> bool {
    name.starts_with("ide_") || name == "pasted_content"
}

/// `text` with each editor or paste block replaced by [`LEFT_OUT`], up to the end of its closing
/// tag or, when it never closes, to the end.
fn without_blocks(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(at) = find(rest, "<") {
        let (before, from) = rest.split_at(at);
        out.push_str(before);
        if let Some(name) = tag_name(from).filter(|name| is_block(name)) {
            out.push_str(LEFT_OUT);
            // A real paste closes as `</pasted_content id="1">`: the closing tag may repeat the
            // opening one's attributes.
            let close = format!("</{name}");
            rest = find(from, &close)
                .and_then(|end| {
                    let after = &from[end + close.len()..];
                    find(after, ">").map(|gt| &after[gt + 1..])
                })
                .unwrap_or("");
        } else {
            out.push('<');
            rest = &from[1..];
        }
    }
    out.push_str(rest);
    out
}

/// The distinct words of the user's own in `text`, counted up to [`MIN_WORDS`]: not the markers
/// of what was left out or redacted, nor a slash command's name.
///
/// One pass that stops at the floor: a prompt at the body limit that holds nothing but
/// placeholders costs its length once, on the path of the hook's delivery.
fn own_words(text: &str) -> usize {
    let mut rest = if text.starts_with('/') {
        text.split_once(char::is_whitespace)
            .map_or("", |(_, rest)| rest)
    } else {
        text
    };
    let mut words: Vec<String> = Vec::with_capacity(MIN_WORDS);
    while words.len() < MIN_WORDS {
        if let Some(after) = rest.strip_prefix(LEFT_OUT) {
            rest = after;
        } else if let Some(after) = rest.strip_prefix(PLACEHOLDER) {
            rest = find(after, "]").map_or("", |end| &after[end + 1..]);
        } else {
            let end = find_char(rest, |c| !c.is_alphanumeric()).unwrap_or(rest.len());
            let Some(first) = rest.chars().next() else {
                break;
            };
            if end == 0 {
                rest = &rest[first.len_utf8()..];
                continue;
            }
            let word = rest[..end].to_lowercase();
            if !words.contains(&word) {
                words.push(word);
            }
            rest = &rest[end..];
        }
    }
    words.len()
}

/// `text` cut to its first and last [`END_BYTES`] when it is over [`MAX_BYTES`], with a line
/// between that says how much is missing. No character is split.
fn shortened(text: String) -> String {
    if text.len() <= MAX_BYTES {
        return text;
    }
    let mut head = END_BYTES;
    while !text.is_char_boundary(head) {
        head -= 1;
    }
    let mut tail = text.len() - END_BYTES;
    while !text.is_char_boundary(tail) {
        tail += 1;
    }
    format!(
        "{}\n[… {} bytes left out …]\n{}",
        &text[..head],
        tail - head,
        &text[tail..]
    )
}

/// The searchable text of a main-agent prompt, from its redacted text, or why it is not kept.
///
/// ```
/// use memory_engine::prompts::{NotKept, searchable};
///
/// assert_eq!(searchable("2. ok"), Err(NotKept::TooShort));
/// assert_eq!(searchable("<task-notification>done</task-notification>"), Err(NotKept::Markup));
/// let summary = "This session is being continued from a previous conversation that ran out of context.";
/// assert_eq!(searchable(summary), Err(NotKept::Continuation));
/// let asked = "why does the login test fail on main?";
/// assert_eq!(searchable(asked).as_deref(), Ok(asked));
/// ```
///
/// # Errors
///
/// The [`NotKept`] reason.
pub fn searchable(redacted: &str) -> Result<String, NotKept> {
    let text = redacted.trim();
    if text.is_empty() {
        return Err(NotKept::Empty);
    }
    if text.starts_with("<!--") {
        return Err(NotKept::Comment);
    }
    if tag_name(text).is_some_and(|name| !is_block(name)) {
        return Err(NotKept::Markup);
    }
    if text.starts_with(CONTINUATION_MARKER) {
        return Err(NotKept::Continuation);
    }
    let text = without_blocks(text).trim().to_owned();
    if own_words(&text) < MIN_WORDS {
        return Err(NotKept::TooShort);
    }
    Ok(shortened(text))
}

#[cfg(test)]
mod tests {
    /// The report names a tag only from the fixed list: a name typed after a `<` is not shown.
    #[test]
    fn an_opening_is_a_label_from_a_fixed_list() {
        for (text, label) in [
            ("why does it fail", "plain"),
            ("  <!-- a template -->", "comment"),
            ("/review the diff", "command"),
            ("<agent-message from=\"x\">hello", "tag agent-message"),
            ("<ide_selection>code</ide_selection> why", "tag ide"),
            ("<confidential-project-name> is late", "tag other"),
            ("<3 this", "plain"),
        ] {
            assert_eq!(super::opening(text), label, "{text}");
        }
    }

    use super::*;

    /// #1394: what a harness writes when a session goes on after its context ran out is not a
    /// prompt of the person. The wording is the harness's own and is pinned here.
    #[test]
    fn a_harness_continuation_summary_is_not_kept() {
        let summary = "This session is being continued from a previous conversation that ran out \
                       of context. The summary below covers the earlier portion of the \
                       conversation.\n\nSummary:\n1. Primary Request and Intent: the heron suite";
        assert_eq!(searchable(summary), Err(NotKept::Continuation));
        assert_eq!(NotKept::Continuation.as_str(), "continuation");
        assert_eq!(
            searchable(&format!("  \n{summary}")),
            Err(NotKept::Continuation),
            "leading space does not hide it"
        );
        // A person who quotes the whole sentence further down is still kept, and so is one
        // whose own sentence only starts as the harness's does.
        let quoted = format!("why does the summary start with \"{CONTINUATION_MARKER}\"?");
        assert_eq!(searchable(&quoted).as_deref(), Ok(quoted.as_str()));
        let own = "This session is being continued from a previous conversation, so where were we?";
        assert_eq!(searchable(own).as_deref(), Ok(own));
    }

    #[test]
    fn which_prompts_are_kept() {
        let same = |text: &'static str| (text, Ok(text));
        let cases: &[(&str, Result<&str, NotKept>)] = &[
            ("", Err(NotKept::Empty)),
            ("  \n", Err(NotKept::Empty)),
            (
                "<!-- template -->\nplease fix the login bug now",
                Err(NotKept::Comment),
            ),
            (
                "<task-notification><task-id>1</task-id></task-notification>",
                Err(NotKept::Markup),
            ),
            ("<command-name>/clear</command-name>", Err(NotKept::Markup)),
            // The other openings met in 7,228 prompts of real session records.
            (
                "<system-reminder>four words of reminder</system-reminder>",
                Err(NotKept::Markup),
            ),
            (
                "<local-command-caveat>the messages below were generated</local-command-caveat>",
                Err(NotKept::Markup),
            ),
            (
                "<command-message>the review skill is running</command-message>",
                Err(NotKept::Markup),
            ),
            (
                "<external-cli-output>four words of output</external-cli-output>",
                Err(NotKept::Markup),
            ),
            // A paste as the harness writes it: its closing tag repeats the id.
            (
                "<pasted_content id=\"1\">a long log line</pasted_content id=\"1\">\nwhy does this log say so?",
                Ok("[pasted text left out]\nwhy does this log say so?"),
            ),
            (
                "<pasted_content id=\"1\">a pasted text and nothing else</pasted_content id=\"1\">",
                Err(NotKept::TooShort),
            ),
            (
                "<local-command-stdout>four words of output</local-command-stdout>",
                Err(NotKept::Markup),
            ),
            (
                "<agent-message from=\"x\">do the thing over there</agent-message>",
                Err(NotKept::Markup),
            ),
            (
                "<cross-session-message>read the plan and answer</cross-session-message>",
                Err(NotKept::Markup),
            ),
            ("yes", Err(NotKept::TooShort)),
            ("2. ok", Err(NotKept::TooShort)),
            ("ok ok ok ok ok", Err(NotKept::TooShort)),
            ("/compact", Err(NotKept::TooShort)),
            ("/review the the the", Err(NotKept::TooShort)),
            same("/review the login flow of the admin page"),
            (
                "key [REDACTED:denylist] [REDACTED:api-key] ok",
                Err(NotKept::TooShort),
            ),
            same("please rotate the database key [REDACTED:denylist] today"),
            same("a < b and b > c holds here"),
            same("<3 this change, ship it today"),
            (
                "<ide_opened_file>The user opened foo.rs</ide_opened_file>why does this test fail on main?",
                Ok("[pasted text left out]why does this test fail on main?"),
            ),
            (
                "<pasted_content id=\"1\">many many pasted words here</pasted_content>",
                Err(NotKept::TooShort),
            ),
            (
                "look at this log and tell me why <pasted_content id=\"2\">never closed",
                Ok("look at this log and tell me why [pasted text left out]"),
            ),
            (
                "<ide_selection>x</ide_selection> explain these four words <ide_selection>y</ide_selection>",
                Ok("[pasted text left out] explain these four words [pasted text left out]"),
            ),
            (
                "an unclosed placeholder [REDACTED:den",
                Err(NotKept::TooShort),
            ),
        ];
        for (text, kept) in cases {
            assert_eq!(
                searchable(text).as_deref(),
                kept.as_ref().copied(),
                "{text:?}"
            );
        }
    }

    #[test]
    fn a_long_prompt_keeps_its_two_ends() {
        let words: Vec<String> = (0..2_000).map(|n| format!("w{n:04}")).collect();
        let text = words.join(" ");
        assert_eq!(text.len(), 11_999);
        let kept = searchable(&text).unwrap();
        assert!(kept.starts_with(&text[..4_000]));
        assert!(kept.ends_with(&text[text.len() - 4_000..]));
        assert!(kept.contains("\n[… 3999 bytes left out …]\n"));
    }

    #[test]
    fn a_cut_never_splits_a_character() {
        // The two-byte characters start at an odd offset, so both cuts fall inside one.
        let text = format!("five distinct plain words z{}", "é".repeat(6_000));
        let kept = searchable(&text).unwrap();
        let (head, rest) = kept.split_once("\n[… ").unwrap();
        let (left_out, tail) = rest.split_once(" bytes left out …]\n").unwrap();
        assert!(head.len() <= 4_000 && tail.len() <= 4_000);
        assert_eq!(
            head.len() + tail.len() + left_out.parse::<usize>().unwrap(),
            text.len()
        );
    }

    /// The bytes `searchable` reads on `text`.
    fn work(text: &str) -> usize {
        SCANNED.with(|n| n.set(0));
        let _ = searchable(text);
        SCANNED.with(std::cell::Cell::get)
    }

    /// The rule runs on the path of the hook's delivery, on texts up to the body limit, so its
    /// work must grow with the length, not with its square: every scan is counted, and eight
    /// times the text may read at most nine times as much. A rescan from the start, as the first
    /// version did after each placeholder, reads 64 times as much. No clock is involved.
    #[test]
    fn the_work_grows_with_the_length() {
        let cases: [(&str, &dyn Fn(usize) -> String); 7] = [
            ("placeholders", &|n| {
                "[REDACTED:aws-access-key]\u{1} ".repeat(n)
            }),
            ("an unclosed placeholder each", &|n| {
                "[REDACTED:x ".repeat(n)
            }),
            ("closed blocks", &|n| {
                "<ide_selection>x</ide_selection> ".repeat(n)
            }),
            ("unclosed blocks", &|n| "<ide_selection>x ".repeat(n)),
            ("nested blocks", &|n| {
                format!("{}{}", "<ide_a>".repeat(n), "</ide_a>".repeat(n))
            }),
            ("closing tags that never end", &|n| {
                format!("why is that so {}", "<ide_a>x</ide_a ".repeat(n))
            }),
            ("angle brackets and one repeated word", &|n| {
                "<a< ".repeat(n)
            }),
        ];
        for (name, make) in cases {
            let (small, large) = (work(&make(1_000)), work(&make(8_000)));
            assert!(small > 0, "{name}: nothing was counted");
            assert!(
                large <= small * 9,
                "{name}: {small} bytes read for 1,000 units, {large} for 8,000"
            );
        }
    }
}
