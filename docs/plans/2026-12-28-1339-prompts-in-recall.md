# feat(retrieval): `recall` also finds the prompts of past sessions (#1339)

## Outcome

A `recall` search answers with today's memories, unchanged, and beside them at most five **prompts** of past sessions:

```json
{"prompts":[{"content":"...","date":"2026-12-02T09:14:07Z","id":-9120,"kind":"prompt","machine":"laptop","scope":"github.com/example/project"}],
 "results":[...],"search":"hybrid"}
```

`results` keeps its ten places, its order and its scores: prompts live in a table and an index of their own, so no prompt can take a
memory's place. The session-start block and the nightly job never see that table. Prompts already stored are added once, by a maintenance
command that first shows its counts. It is built now (settled 2026-12-28). Whether it helps is asked on real searches, at rollout step 3, whose rule drops it.

## What is known

- **Hardly any session searches yet, so nothing shows yet that this feature helps.** In a deployment in daily use, the call records (2026-12-18 to
  2026-12-27) hold no `recall` made by a session, only release checks and two calls by hand; of 659 sessions on one machine, one had loaded the
  memory tools (#1344). Since #1346 the session-start block and the server's `instructions` say when to search, and #1344 counts again after a week
  of use. The build does not wait for that count; rollout step 3 does.
- **What that deployment stores** (counts only). In 7 days, 2,559 main-agent prompts with text:

| Opens with | Prompts | Kept? |
|---|---|---|
| Plain text | 1,884, of which 1,301 distinct; 130 under 20 characters, 20 over 8,000 | Yes, under decision 2 |
| `<agent-message`, `<cross-session-message` | 518 | No |
| `<!--` | 107 | No |
| `/command` | 50 | Only with enough words of its own |

  27 hold a marked paste and 57 a redaction, 48 of these in messages of other sessions. Over eleven months the segments count 21,062 prompts of every
  actor, subagent starts included: at most about 110 MB if short, and two hours of embedding, for the whole history.
- Every prompt is stored in full, redacted, as an event; `recall` never reads one (ADR-0020 §6).
- **Can a search find them?** LongMemEval-S (public, general chat): of its 896 marked messages, 842 are the user's. A stand-in, not ME's server:
  full-text search alone (SQLite's FTS5, ME's tokenizer and query form), one store per question, 479 questions, every assistant message
  counted as a memory, no prompt filtered.

| Answer | User's marked messages found | Assistant's | Questions with all of them |
|---|---|---|---|
| Today: 10 memories | 0 of 842 | 52 of 54 | 49 |
| One mixed list of 10 | 613 | 52 | 339 |
| **10 memories + 5 prompts** | **588** | **52** | **328** |
| 10 memories + 5 prompts, each with the answer's first 300 characters | 610 | 52 | 333 |
| 10 memories + 3 prompts / + 10 prompts | 525 / 678 | 52 / 52 | 285 / 378 |

  It does not show that prompts help coding work, where final messages carry more. A rival was developed on this set, and 54 assistant
  messages are too few to prove that a mixed list costs nothing.
- **Why an index apart.** With prompts in the memories' own full-text index, today's ten results change for 385 of the 479 questions (1.4 places on
  average), because `bm25` weighs words over the whole index.
- **What it costs.** Synthetic store, random 1,024-dimension vectors, a laptop with a warm cache; not ME's code, and
  no similarity computed:

| Prompts, beside as many memories | Disk | Adding them | Fetching the memories' vectors, before and after | Fetching the prompts' vectors + full-text search |
|---|---|---|---|---|
| 6,000, 264 bytes on average | 29 MB | 0.3 s | 12 ms, 12 ms | 7 + 3 ms |
| 30,000, 252 bytes | 145 MB | 1.9 s | 72 ms, 71 ms | 36 + 16 ms |
| 6,000, 1,732 bytes | 44 MB | 0.6 s | 13 ms, 12 ms | 11 + 4 ms |

  A cold or slow disk was not measured. Vectors are the slow part of the first pass: at ADR-0020's 2.8 chunks a second, 6,000 prompts of one
  chunk take about 36 minutes in the background. Full text finds them at once.

## Decisions

1. **What is searched: the prompt alone.** The answer's first lines found 22 more messages of 842. They would make each prompt wait for its
   answer and be rewritten, and the final message is already a memory.
2. **Which prompts are kept.** One function of the engine, redacted text in, searchable text or a reason out, for live capture, imports and
   the first pass alike. Every cut falls on a character.
   - *Never:* a subagent's prompt; an empty one; one that opens with a markup tag (`<task-notification>`, `<command-name>`,
     `<local-command-stdout>`, `<agent-message>`, `<cross-session-message>`, …), the editor's `<ide_…>` and `<pasted_content …>` excepted; one that
     opens with an HTML comment (`<!--`): people do not start a request so, templates do. None of the 107 was read, so the dry run counts them apart.
   - *Cut out:* the blocks of those two, up to their closing tag, replaced by `[pasted text left out]`. A block that never closes is cut to the end.
   - *Never:* fewer than 4 distinct words after that, a slash command's name and `[REDACTED:…]` not counted. It is ME's floor for a final
     message in the session-start block and drops "yes" and "2. ok". In LongMemEval-S no marked user message is that short and one is under 8.
     A short answer is not kept with its question: a new kind of text to build, for little.
   - *Shortened:* over 8,000 bytes, the first and last 4,000, with a line between that says how much is missing: the user's own words sit
     around a paste, not inside it. The event keeps the whole.
   - *Redacted ones are kept* with their placeholders, as memories are.
3. **A prompt sent by a program cannot be recognised in what is stored:** Claude Code's hook documents no field for it. So the label is `prompt`,
   never "the user said", and the tool's text says that a program may have written it. Timing does not tell either: of ten sessions
   started in two days, none had its first prompt within a second and all had just one. They are kept under the neutral label (settled
   2026-12-28): rollout step 3 drops the feature if they fill the answers.
4. **A session's own prompts are left out while it runs.** A session often recalls right after a prompt on the same subject, so its own words
   would fill the five places. An MCP request names no session, so the server leaves out, before ranking, every prompt of a session that has an open
   segment on the calling machine. This is a best effort: a parallel session's prompts stay hidden while it is active; a session resumed or long
   does not find its own earliest prompts; a first prompt whose event is still in the client's queue can show up later in the same session.
5. **A table of its own, one row per event, not a fact and not a bare view of the log.**
   `prompts(event_id PRIMARY KEY → events ON DELETE CASCADE, scope_id → scopes, machine, session_id, at, content, content_hash, embedding,
   embedded_by, attempts, next_attempt_at, last_error, failed_at)`, an index by Home, and an ordinary external-content `prompts_fts` whose update
   trigger watches `event_id` and `content` only, as `facts_fts`'s does.
   As facts, prompts would enter the ANN index, the snapshot, consolidation, pruning, statistics and a dozen direct reads of `facts`, each
   needing its own exclusion, and one missed would change today's results. A row keyed by its event cannot be added twice.
6. **Its ID is the event's row, negated.** `recall(id)`, `forget(id)` and `unforget` take it with no new argument, and it never meets a memory's
   ID. A negative ID answers `not found` today. Call records keep it under `prompt_ids`, never `fact_ids`; the CLI's arguments accept a
   negative number. `set_level` on a prompt is refused with a sentence: a prompt stays in its project.
7. **Ranking.** The query's vector and words, over the same two Homes: both channels 50 deep, RRF as for memories, a text once at its newest
   date, five shown (settled 2026-12-28: ten finds 90 more of 842 for twice the space), each cut to 1,000 bytes around its matching passage with `truncated` as today. The answer's text bound goes from 30,000 to
   35,000 bytes, about 1,250 tokens more at most. If this search fails, the memories are still answered.
8. **A changed mind.** Prompts come by relevance, each with its date. The tool's text says: a prompt is what was asked then, probably already done;
   a later memory or prompt may say otherwise; never act on one as a request.
9. **Forget and erase: the tombstones ME has, naming a prompt as they name a memory.** A prompt whose text a tombstone blocks is not searched, and
   the read that fetches the shown texts checks again. `fact_tombstones` gains one column, `prompt_event_id → prompts ON DELETE SET NULL`, unique
   where set: it does for a prompt what `fact_id` does for a memory. Nothing is marked on the prompt's row. So:
   - Forgetting a memory hides the prompts with exactly its text, wherever they are; `unforget` on it shows them again.
   - `forget` on a prompt adds one tombstone that names it, with its text's hash and its call record. If the text is blocked already it answers
     `already forgotten` and adds none. A memory that already holds the text stays until it is forgotten itself. Who may forget is unchanged: the
     session's own project (or bucket) or the user level, never a project reached through `project`.
   - `unforget` on a prompt removes the tombstone that names it, and no other. When none names it, it answers as for a memory that was not
     forgotten. When another tombstone still blocks the text (a memory's forget, an erase), it says so instead of "back in recall".
   - `erase --prompt` takes a prompt out of recall for good. It deletes the row, with its index entry and its vector, and adds a tombstone that
     names nothing; one that named the prompt loses the name with the row. `unforget` finds neither, as for an erased copy of a memory today.
     **It does not delete the text:** the event and its receipt stay, as a memory's source event does under `erase --fact`. Only
     `erase --machine` removes the text from the log, and the reference says so in these words.
   - Live capture writes the row whether its text is blocked or not, since every read filters: a prompt typed while a memory of the same text was
     forgotten shows with the others after `unforget`. The first pass skips a text that is blocked when it runs, so it never brings an erased
     prompt back; a later run adds the prompts of the history whose block was lifted since. A repeated delivery is a duplicate and adds nothing.
   - Limit: forgetting a memory does not hide a prompt that said the same in other words, as with final messages today.
10. **Privacy.** The same rule as memories: the session's project (or its machine's bucket) and the user level; another project only through
    `project`. Prompts are never at user level, so none leaves its project unasked. ADR-0021's Audiences are not built yet; when they are, they
    bind this table as they bind `facts`. What changes: a secret that redaction missed in a prompt can now come back in an answer, where before it lay
    in the store. An unquoted plain-word password is the known gap. The first pass redacts again with today's rules and the denylist,
    since older events met older rules.
11. **Vectors.** The drain takes memories first and a prompt only when no memory is due, on purpose: new memories never wait behind the history, and
    a prompt without its vector is still found by its words. While memories keep coming due, during an import for instance, the prompts' vectors
    wait, with no bound; `status` shows how many. Retry and back-off follow the queue's rules. **One identity counts, the same at every step:**
    the fingerprint of the embedding provider that the server runs with (ADR-0015, the served artifact included), as a digest. The drain and
    `recall` both hold it already, and the drain passes it to the queue's selection, which takes it as an argument. The drain stamps it in `embedded_by` on each vector it writes and on each refusal; it takes again every row
    stamped otherwise, and leaves alone a row refused under this identity. A search reads only the vectors stamped with the identity that
    embedded its query. The table never reads or writes `embedding_spaces`: each row says what made its vector, so a prompt's vector neither sets
    nor needs the store's recorded identity, whose check of the provider at start is unchanged. So a
    fresh store, a change of model, one made by an older release or under the same space name need no clearing step and no order of events.
12. **The way back deletes nothing.** Schema 22 to 23 only adds the table, its index and triggers, and the column of decision 9, each only where it
    is absent. The downgrade script lowers the version and leaves them in place, as it does for schema 22's objects; going up again finds them. An older release's `erase --machine` still empties the rows
    and their index through the foreign key, and its tombstones still block. **What an older release's JSON export loses:** the table, so the
    vectors and the retry state, and the name on a prompt's tombstone. After a restore from one, `index-prompts` builds the rows again and the
    drain their vectors; the tombstones, which it does hold, keep forgotten and erased texts hidden, and a prompt forgotten before can no longer
    be brought back by `unforget`. Whoever needs more than that stops the server and copies the store's files before going back.

## Implementation sequence

Test first in each. Paths are under `crates/`.

- [ ] **1. Prompts are kept in their table; nobody reads them yet.** `me-backend-sqlite` (`store/prompts.rs`, `store/schema/`, `store/{lifecycle,erase}.rs`),
  a `PromptStore` trait in `me-storage`, `memory-engine/src/engine/{lifecycle,embed_queue}.rs`, the CLI's `erase`, `status`, export and restore.
  - First, a real capture of another session's message and of a scheduled one (`memory-engine-mcp/tests/fixtures/claude-code-hooks/capture.sh`): the tag
    rule must rest on what the hook sends.
  - `which_prompts_are_kept`: a table of the rules of decision 2 with the reason for each refusal, unclosed tags and multi-byte cuts included.
  - `a_prompt_commits_with_its_event`: live and imported, in the delivery's one transaction; a duplicate delivery adds none; a prompt whose text is
    blocked gets its row and is not shown.
  - `a_memory_is_embedded_before_any_prompt`; `status` counts waiting prompts apart from waiting memories.
  - `erase --prompt` leaves no row, index entry or quoted error, and neither a repeated delivery, `unforget`, nor the `unforget` of a memory with
    the same text brings the prompt back; `dump events` still shows its text, and `--machine` takes the events too. An export restored holds the
    same prompts and tombstones, names included: the snapshot's tombstone gains an optional prompt name, a snapshot without it restores as
    today, and restore writes the prompts before their tombstones.
  - `a_vector_of_another_model_is_not_searched`: the provider's identity changes under the same space name, once while a prompt is being embedded,
    then a reopen: the old vectors are not read and are made again. On a fresh store, a prompt refused before any vector exists is taken once,
    not in a loop, and again only under another identity.
  - Schema 23, `downgrade_v23_to_v19.sql` in place of the present script: down, a machine erased there, up again; strict FTS5 `integrity-check` on both
    indexes each time, and a prompt forgotten before going down is brought back by `unforget` after going up.
- [ ] **2. `recall` shows them.** `memory-engine-mcp/src/tools/{recall,forget,set_level}.rs`, the engine's search, `unforget`, the ADRs.
  - `memories_answer_as_before`: `results` is byte-identical with and without 1,000 prompts nearer to the query than any memory; so is a session start.
  - `prompts_come_beside_the_memories`: at most five, a text once, no key when none; none of a session open on the calling machine; another
    project's only with `project`; full text alone when the embedder is down.
  - `recall(id)` on a prompt: what a search could return, else `not found`. `forget` on one reached through `project`: `not found`. Each rule of
    decision 9 in both directions, with `unforget`, two prompts of one text, and a text blocked by a memory's forget as well. A prompt typed while a memory of its text was forgotten shows after that memory's `unforget`. A forgotten
    memory that was then erased keeps its block when a prompt of the same text is unforgotten, with its forget record present or deleted. A
    forget that commits between the search and the read of the texts hides the prompt.
  - The call record keeps `prompts` (ID, rank, scores, bytes shown) apart from `results` and `fact_ids`, so today's log queries keep their meaning.
  - ADR-0020 §6, §8, §9 with an amendment note; ADR-0001's list of projections gains a third.
- [ ] **3. The prompts already stored, all of them.** `memory-engine-cli index-prompts [--dry-run]`, server stopped, store lock held.
  - It walks the main-agent `prompt` events that have no row, in transactions of 1,000: a stopped run continues, a second run writes nothing. An event
    with a malformed payload, no text or the root scope is counted and skipped.
  - The dry run prints counts by reason, opening tag or comment, size and source, the expected disk and vectors, and no text.
  - It loads the denylist as `bootstrap` does (`load_secret_denylist`) and refuses to run without one.
  - Tests: a resumed run equals an uninterrupted one; erased and forgotten prompts stay so; dry-run counts equal the write's. After the restore of
    an export without the table and without names on the tombstones (an older release's), the rows come back and no forgotten or erased text does.

Slices 1 and 2 ship in one release; 3 runs after it is stable.

## Rollout, and what makes us drop it

1. On a copy of the production store on the production disks: the migration, slice 3's write, then 40 logged searches with and without prompts.
   **Pass:** the memories are the same, and the slowest answer is under a second.
2. Release, dry run, the owner reads the counts, write.
3. **Does it help?** This step waits for its material: 100 searches made by sessions after the release, release checks and calls by hand left out
   (`docs/reference/recall-log.sql` counts them).
   - Draw 30 of them at random, at most three per session, distinct queries.
   - For each, beside the ten memories as logged, two lists in random order: the prompts that the answer really showed, and the five best memories
     that it did not show (full text, as of the call). Does the list hold something true and useful to the query that the ten do not? A model
     judges; the owner checks ten. Only counts leave the store.
   - **Drop** if the prompts help on fewer than 4, or if on more than 10 their list is mostly program-written or repeated text: revert slice 2 and
     drop the table and the tombstones' column; events and tombstones stay. The count for the five more memories is recorded beside it and is not part of the rule.
   - It is a stop rule, not a proof: 4 of 30 is anywhere from 4 % to 31 %. No tool was tuned on these queries.
   - If the plugin comes to search on each prompt (#1344's next remedy), decisions 4 and 7 are read again first: the query is then the prompt itself.

## Left out

Prompts in the session-start block. Per-prompt recall. Subagents' prompts. A prompt joined to its answer, or neighbouring messages. A reranker
(#855), sentence vectors (#1084), an ANN index for prompts. Distilling prompts at night (ADR-0022 reads none). A switch to turn prompts off.
Telling program prompts by the entry point the plugin runs under (`CLAUDE_CODE_ENTRYPOINT`, seen but undocumented): the first
follow-up if rollout step 3 shows many of them.

## Open decisions

- **D. Does a prompt's vector set the store's recorded embedding identity?** Codex, round 5: on a fresh store whose only vectors are prompts', a
  restart with another provider meets no recorded identity to refuse it. *Recommended:* no. Each prompt row names what made its vector, a search
  compares only vectors of the query's own identity, and the rows of another one are made again: that restart costs time and mixes nothing. The
  recorded identity guards the memories' vectors, which carry no name. agy read the separation as settling its own finding.
- **E. Rollout step 3 has no end if sessions do not come to search.** *Recommended:* no date. #1344's count says whether they do; until 100 searches
  exist the feature costs its disk and its place in the drain, and it stays unjudged.

## Documentation

The ADRs in slice 2. `docs/reference/mcp-server.md` (answer, call record, capture table), `redaction.md` (what a missed secret in a prompt now
reaches), `cli-inspector.md` (`erase --prompt`, `index-prompts`), the plugin's skill text with its next release.

## Testing

Named in each slice: unit tests for the rule, integration tests over HTTP for the answer, the migration and its way back on a store of schema
22. No timing test stands in for a slow disk: rollout step 1 does.

## Verification

Each slice: every command of "Verify" in `AGENTS.md`, unpiped, on the final commit, with the MSRV build. Slice 1 also runs the downgrade
script with the `sqlite3` shell. Skipped: the image build, unless `Cargo.lock` changes; the plugin's gate, untouched.

## Resolution

Reviewers: agy (`gemini-4-hydrogen-medium`) and Codex (`gpt-6.1-terra`, medium). Rounds 1 and 2 on the whole plan; in both Codex said that it had
not read the whole call graph. Round 3 on decisions 5, 6, 9, 11 and 12. Rounds 4 and 5, on 2026-12-28 with new sessions, on decisions 9, 11 and 12
as rewritten after round 3. agy's round 5 is LGTM. Codex's round 5 findings are answered below with the fix it named; nobody read those last
fixes afterwards, and one finding is open decision D.

| Finding | By | Outcome |
|---|---|---|
| 1. Prompts as facts reach the ANN index, snapshot, consolidation, archive, statistics and direct reads; two filtered full-text indexes over one table cannot be rebuilt | both | Taken: a table of their own (5) |
| 1. The way back lost forgets and vectors | both | Taken: nothing is deleted (12) |
| 1. The first pass could duplicate, or bring back erased prompts; the CLI ignored the denylist | both | Taken (5, 9, slice 3) |
| 1. An open segment is not surely the calling session | both | Kept as a best effort, failure cases written (4) |
| 1. Step 0 compared unlike lists, on unlinked calls | both | Taken; its question is now rollout step 3 |
| 1. Slice for the plugin's entry point; LongMemEval run that decides nothing | agy | Both cut |
| 1. Audiences are not enforced | Codex | Not taken: none exists yet (10) |
| 2. A mark on the row cannot say which forget hid it, nor survive replay | both | Taken: tombstones, checked at read (9) |
| 2. An erased prompt can be delivered again | Codex | Taken: the event and its receipt stay, so a second delivery is a duplicate (9) |
| 2. A change of model leaves old vectors | both | Taken: each vector names the model that made it (11) |
| 2. Retry columns, trigger scope, negative numbers in the CLI, `fact_ids`, events used by a memory, quoted errors | agy | Taken (5, 6, 9, slice 1) |
| 2. `forget` through `project`; slice 1 before `forget` works on prompts | Codex | Taken: own project only; tombstones already work in slice 1 |
| 2. Prompts can wait long for vectors | Codex | Accepted on purpose (11) |
| 2. History limit undefined | Codex | Taken: all of it, no option |
| 3. A prompt's ID leads to no forget record; two forgets of one text | both | Taken: one tombstone per text, found by its hash (9) |
| 3. An erase could be undone by `unforget`; deleting the event touches other rows | Codex | Taken, by cutting: the event stays, the erase's tombstone has no record (9) |
| 3. A space's name can come to mean another model; a request in flight; old refusals | both | Taken: a digest of the identity (11) |
| 3. An older release's export lacks the table | Codex | Taken as a stated limit (12) |
| 3. A forget between the search and the answer | Codex | Taken as far as for memories: checked again when the texts are read (9) |
| 3. A cascade does not fire the delete trigger, so the text index would keep erased prompts | agy | Refused: tried on SQLite 3.55.0, events deleted, strict `integrity-check` passes. Slice 1 tests it on the bundled SQLite |
| 4. A prompt's forget tombstone has the shape of an erased forgotten memory's, so `unforget` by hash lifts the wrong block | both | Taken: the tombstone names its prompt (9) |
| 4. `erase --prompt` leaves the text in the event log | Codex | Taken as the stated contract, the one of `erase --fact` (9) |
| 4. No identity to compare with on a fresh store; a refused prompt taken again in a loop; a query and vectors of two models during a change | both | Taken: the running provider's identity at every step (11) |
| 4. Prompts' vectors can wait for ever behind memories | Codex | Accepted and stated (11) |
| 4. What an older release's export loses is not listed | Codex | Taken (12, slice 3) |
| 5. Going up again fails on the column left in place | Codex | Taken: added only where absent, with its test (12, slice 1) |
| 5. A prompt captured while its text was blocked stays absent after the memory's `unforget` | Codex | Taken: live capture always writes the row (9) |
| 5. The queue's selection lacks the identity; a file copied under WAL; the snapshot's field and the order of restore | Codex | Taken (11, 12, slice 1) |
| 5. A prompt's vector does not set the store's recorded identity | Codex | Not taken: open decision D |
