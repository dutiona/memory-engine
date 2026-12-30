# feat(recall): lead with what the project holds about a ticket that the query names (#1411)

## Outcome

A `recall` query that is, or holds, a ticket or pull request reference of the caller's project answers first with the memories and past
prompts of that project that name the same ticket, the texts that say the most about it before the status lines. A query with no
reference, and a query made outside a project, run the same reads and give the same answer as today. On the 30 judged prompts FOUND
goes from 13 to 18 or more, measured once, blind, by the procedure that gave the 13.

## Constraints

- #1411: "A query that is a reference returns first the memories and past prompts of the caller's project that name the same number;
  texts that only resemble the query follow."
- #1411: "A number that names another ticket in another project does not lead the answer." "A query with no reference ranks as before."
- #1411: "Measured on the same 30 prompts with the same two readers: found for at least 18 of 30 (13 before). The pull request gives both
  numbers." "The reference says how a reference is searched."
- No model; closeness does not select; the search stays inside the caller's project and the user's level; the 1,024-byte cap stays.
- ADR-0020: prompts come beside the memories, never among them (#1339); a text of one Home takes one place (#1297); what a session may
  see (its Homes, forgotten and erased texts, the open session's own prompts) is decided by the reads that exist, and stays theirs.
- Public repository: fixtures are invented (`#1234`, `example.com/example/proj`); no text, count by project or name from a real store.
- One order, fixed here. It is not chosen or tuned on the 30 prompts.

## Implementation sequence

- [ ] **1. Count on the copy, before any Rust (no commit; no judging).** The lane's read-only script, run by the orchestrator, for each
  of the 30 references: whether item 2's rule recognises the query string at all; the live rows of the prompt's project whose text
  holds the number's token, at ALL dates, for memories and for prompts; of those, the rows that name the ticket by item 2's rule, by kind
  (kept on purpose, a session's final message, an imported note, a compaction summary).
  - Stop and bring the table to the approver if fewer than 25 of the 30 query strings are recognised (the rule misses how tickets are
    written), or if any reference has 200 rows or more holding the token (then the lead's read of items 3 and 4 may be cut, and its own
    limit, `LEAD_READ`, is raised above the largest count before going on; `REREAD`, the copies' read, stays 200).
  - Nothing is ranked or judged here: the order below is not tried on the acceptance sample.
- [ ] **2. Recognise a reference of the caller's project and log it; ranking unchanged.** New
  `crates/memory-engine-mcp/src/tools/reference.rs` (`mod reference;` in `tools/mod.rs`), used by `search` in `tools/recall.rs`.
  - Red: `cargo test -p memory-engine-mcp --all-features --lib reference` on the table below; `--test recall_reference` (new file): the
    record of `recall("#1234")` in a project has `settings.lead == {"policy":1}`; those of `1234`, of `kestrel`, and of `#1234` asked
    from a machine's bucket have no `lead`.
  - `fn tickets(text: &str, own: &ProjectKey) -> Vec<&str>`: the numbers of the caller's project that `text` names, by one pass over
    digit runs, by hand (this crate has no regex dependency). The same function reads the query and every stored text, with the same
    `own` (`homes[0]` when it is a project; a bucket recognises nothing). A run of digits counts when it does not start with `0`, no
    letter, digit or `_` follows it, and what stands before it is one of:
    - **bare:** `#`, itself at the start of the text or after whitespace or one of `( [ { < " ' ,`. It is the project's own ticket.
    - **keyword:** `issue`, `ticket`, `pr`, `mr` or `pull request`, any case, as a whole word (not preceded by a letter or digit), then
      optional whitespace and an optional `#`, at least one of the two. It is the project's own ticket.
    - **qualified:** `<owner>/<repo>#`, two segments of `[A-Za-z0-9._-]` at a boundary as for bare. It counts only when
      `<owner>/<repo>` equals the last two segments of the project's key, case ignored. One segment (`repo#1234`) is never recognised.
    - **URL:** `://<host>[:port]/<path>/issues/<n>` or `/pull/<n>`, where `<host>/<path>` equals the project's key (the port and a
      final `/-` dropped, case ignored); what follows the number may be `/…`, `#…`, `?…`, closing punctuation (one of `. , ; : ) ] > " '`) or the end.
    Anything else is no reference, and a reference to another repository is not this project's.
  - Table, in `example.com/example/proj`, naming ticket 1234: `see #1234.`, `(#1234)`, `PR 1234`, `PR#1234`, `Pull request 1234`,
    `issue #1234`, `example/proj#1234`, `Example/Proj#1234`, `https://example.com/example/proj/issues/1234`,
    `https://example.com:8443/example/proj/pull/1234/files`, `(see https://example.com/example/proj/issues/1234).`. Not: `1234`, `#12345`, `#1234a`, `#01234`, `&#1234;`, `abc#1234`,
    `_#1234_`, `1234 ms`, `port 1234`, `tissue 1234`, `v1234`, `proj#1234`, `other/proj#1234`, `other/repo#1234`,
    `https://example.com/other/proj/issues/1234`, `https://example.com/example/proj#1234`, `issue-1234`, `GH-1234`.
  - Commit: `feat(mcp): recognise a ticket of the caller's project in a recall query`
- [ ] **3. The project's memories that name the ticket lead.** `recall.rs`, `reference.rs`, `passage.rs` (`FUNCTION_WORDS` becomes
  `pub(crate)`: the lead's size reads it).
  - The read: only when the query names a ticket of the project. Beside today's reads, which stay as they are (the 10-result read, and
    the 200-deep one when copies fill the ten), one more `execute_query` with `scope_exact_set([scope[0]])`, the numbers as full-text
    terms, `limit(LEAD_READ)` (a constant of its own, 200) and no vector: the same engine call, so the same Homes, forgotten and erased texts as today. It runs even when
    today's search has no searchable response; its failure fails the call, as the 200-deep read's does.
  - The lead: off the runtime (`cpu`), keep the hits whose text names an asked ticket (`tickets`), fold ALL of them by
    `one_per_text`'s identity (a Home and a folded text: one place, its best copy) without that helper's cut at ten, and order the
    texts by Decision 1. The first `LEAD` of them lead: 10 when the query holds
    nothing but references and function words, 5 otherwise. Today's results follow, without a text that already leads in the same Home, up to
    ten in all. So a sentence with a reference keeps five places for what today's search finds, and loses the other five to the lead.
  - The passage of a leading text is found by the numbers, not by the whole query: `once_each` takes the passage query for each entry.
  - Red, in `tests/recall_reference.rs`, no embedder: `a_buried_decision_leads` (12 short final messages name `#1234`; a final message of
    60 distinct words decides it; another of 60 lists eight tickets; a compaction summary names it; a memory kept on purpose rules in 12
    words: the answer is the kept ruling, then the 60-word decision; today the decision is outside the ten; where the summary
    comes is the order key's unit test); `another_ticket_of_that_number_does_not_lead` (`other/proj#1234`, `#12345`, `1234 ms` in the project, a long
    `#1234` at the user's level and one in another project: the project's one short line on `#1234` is first);
    `a_sentence_keeps_five_places` (12 naming texts, 8 on the kestrel, the query `why does the kestrel nest, see #1234`: five name the
    ticket, then the five that today's search ranks first); `copies_of_a_leading_text_take_one_place`;
    `the_passage_shows_the_ticket_asked` (a text over 3,000 bytes with the query's other words early and `#1234` late, asked with
    `why does the kestrel nest, see #1234`: the part shown holds `#1234`); `outside_a_project_nothing_leads`;
    `a_query_without_a_reference_is_answered_as_before` (the answer and the record equal today's, `lead` absent).
  - Log: `settings.lead` gains `read` (hits of the token; equal to `LEAD_READ` means the read was possibly cut) and `named` (texts
    that lead); a leading entry of `results` has `"lead": true`, with null scores when today's search did not rank it. The tests
    above assert these fields.
  - Commit: `feat(mcp): lead a recall with the project's memories that name its ticket`
- [ ] **4. The past prompts that name it lead `prompts`.** `recall.rs`; `search` in `crates/me-backend-sqlite/src/store/prompts.rs`;
  `docs/reference/api.md` (the sentence on the channels' depth).
  - Red: `cargo test -p me-backend-sqlite --all-features a_limit_past_the_channel_depth_is_read` (60 texts, full-text only, limit 60:
    60 come; 50 today, each channel stopping at `DEPTH`). In `recall_reference.rs`, `prompts_that_name_the_ticket_lead`: six short
    prompts and a long one on `#1234`, sessions ended: the long one is first and five are shown, its passage holding the number; one of a
    session open on the calling machine, a forgotten one and an erased one never come; the same text in the project and at the user's
    level takes one place, the project's; a listed name in a leading prompt is shown redacted. A unit test of the merge: given a failed second read,
    today's prompts come back unchanged.
  - Change: each channel reads `DEPTH.max(limit)` texts, so a call with limit 5 reads as today. `prompts` makes a second
    `search_prompts` over `scopes[..1]` with the numbers' terms, no vector, limit `LEAD_READ` and the same machine: the same visibility path
    as today. The hits that name the ticket are ordered as item 3 (no kinds: every prompt is a person's or a program's request), merged
    with today's by their stored text (the bytes the store's content hash is taken over), the project's copy kept; 5 lead with a reference alone, 3
    otherwise, five shown in all. Every prompt shown passes `as_listed_now`; a leading one gets its passage by the numbers. A failure of
    the second read is logged and today's prompts are answered.
  - Log: `lead.prompts = {read, named}`, `"lead": true` on the entries, null scores for a leading prompt that today's search did
    not rank; asserted by the test above.
  - Commit: `feat(mcp): lead the prompts of a recall with those that name its ticket`
- [ ] **5. Say it.** `definition()` in `recall.rs`; the documents below. No new member of the answer.
  - Red: a test added to `lean_surface.rs`: `recall`'s description holds this sentence, after the 1,024-byte one: "When the query names a ticket
    or pull request of this project (`#123`, `owner/repo#123`, `issue 123`, its URL), this project's memories and prompts that name the
    same one come first."
  - Commit: `docs(mcp): say how recall searches a ticket that the query names`
- [ ] **6. Measure the built server, once (no commit).** On one copy of a real store, the lane runs main and the branch with the 30
  references, each answer cut as the baseline's was (items dated at or after the prompt, the prompt's own row and a prompt of its exact
  text dropped; the first three memories and three prompts left are shown, without any mark of what led). The two readers of the
  baseline judge both sets in one pass, mixed and unlabelled, with the baseline's instructions.
  - The pull request gives: FOUND on main as measured now (and says if it is not the 13 recorded, with the reason if known), FOUND on
    the branch, every prompt FOUND on main and not on the branch, and the number of answers where the cut dropped a leading text.
  - 18 or more on the branch, and no more than 2 prompts lost: the piece ships. Otherwise it stops, and the table goes to the approver.
    No second order is tried on these 30 prompts.

## Documentation

- `docs/reference/mcp-server.md`: in "`recall`, a search", what counts as a reference of the project and what does not, that only the
  project's own texts lead and nothing leads outside a project, the order, the five places a sentence keeps, that the lead reads at
  most `LEAD_READ` texts holding the number, with the value the code has (200, or more if item 1 raised it); in the prompts section, the same for prompts; in the recall log list, `settings.lead` and `lead`.
- `docs/design/adr/0020-harness-neutral-lifecycle-api.md`: "The #1411 amendment" after #1297's, whose line "The order stays by
  relevance: remembered memories do not come first" it bounds: for a query that names a ticket of the project, the texts that name it
  come first, in this plan's order, and relevance orders the rest.
- `docs/reference/api.md`: `search_prompts` reads each channel to the larger of 50 and its limit.

## Testing

- Unit: the recognition table, both directions; the order key on built facts, one pair for each step of Decision 1.
- Integration: `tests/recall_reference.rs`, with no embedder. `a_buried_decision_leads` reproduces how the search fails today, not how
  often: it is no proof of FOUND.
- "Ranks as before": `recall_prompts.rs`, `recall_log.rs`, `recall_budget.rs` and `lean_surface.rs` pass unedited but for item 5's
  sentence, and `a_query_without_a_reference_is_answered_as_before` compares the whole answer and record.
- Not tested in the repository: whether the order finds what a person meant. Item 6 measures it, once.

## Verification

- `cargo test -p memory-engine-mcp --all-features` and `cargo test -p me-backend-sqlite --all-features` after each item: all pass.
- Before the pull request, every command of "Verify" in `AGENTS.md`, unpiped, the fuzz build and the Sphinx build included. No image
  build for the gate: `Cargo.lock`, `Containerfile` and `.containerignore` do not change. Then item 6.

## Decisions

1. **The order of the texts that name the ticket**, fixed steps, no threshold, higher first at each step: (1) the number of the asked
   tickets it names; (2) for a query with other words only: ranked by today's search before unranked, then today's rank; (3) its kind:
   kept on purpose (`MemoryKind::Remembered` with no `session_id` in its metadata: `remember` or a memory file), then a session's final
   message or an imported note, then a compaction summary; (4) its distinct words divided by the distinct tickets it names, so a
   one-line status and a roll-up of eight tickets come after a text that is about this ticket; (5) the newest; (6) the highest ID.
   Prompts skip step 3. Not used: importance (it decays and is near-equal), pins (no tool sets them), cosine, tags (imports only).
2. **Where: in the tool**, as a pure module and one more read a table through the calls that exist. A query without a reference costs
   nothing more. The engine learns neither tickets nor project keys; the store changes only to honour a limit over 50.
3. **Recognition is strict**: the project's own tickets only, by the forms of item 2. An unqualified `repo#1234`, another owner's
   repository of the same name, `issue-1234` and `GH-1234` are not recognised: such a query is answered as today.
4. **The lead is the project's alone.** A text at the user's level keeps today's rank, whatever it names; outside a project (a
   machine's bucket) nothing leads.
5. **The lead reads at most `LEAD_READ` (200) texts that hold the number**, shortest first by the index's own rank. Item 1 counts
   whether any of the 30 references reaches it; the log says when a read was possibly cut (200 read is 200 or more stored). The answer claims nothing about absence.
6. **Nothing new in the answer.** The description says what comes first; the record says what led.

## Decisions for the approver

1. **An amendment of ADR-0020** bounds #1297's line "remembered memories do not come first": for a query that names a ticket of the
   project, the texts that name it lead in Decision 1's order. If that line is the owner's, the amendment is theirs to accept.
2. **A sentence with a reference gives five of its ten places to the lead** (three of five for prompts). It keeps what today's search
   ranks first, and loses its sixth to tenth results.
3. **The order is fixed before it is measured, and measured once.** Item 6 is blind and re-measures main beside the branch. Under 18,
   or with more than 2 prompts lost, the work stops with its table: no retuning on the same 30 prompts.
4. **Strict recognition will miss some real spellings** (`GH-123`, `repo#123`, `issue-123`). Item 1 counts how many of the 30 it
   recognises before any Rust; under 25, the rule is brought back to you.
5. **Two measures by the orchestrator on a copy**: item 1 (a read-only count) and item 6 (main and the branch served on the same copy).

Left out: a larger query cap (a reference is short); linking a pull request to its ticket (needs the forge); a count of what names the
ticket in the answer; a lead at the user's level; any use of a model.
