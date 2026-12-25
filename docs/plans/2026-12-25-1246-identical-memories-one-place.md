# fix(context): identical memories take one place in the session-start block (#1246)

## Outcome

A session start shows one item for memories of one Home whose text is the same after whitespace and case folding, and the
room this frees goes to the next memories. The recall-log row still names every copy, with the ID that stands for it.
Three copies of one text no longer fill the three seed slots, so the search of a start begins from three different
memories. Nothing is stored, changed, retired or forgotten.

## Constraints

- "Expected: one item per distinct content within a visibility class, the other ids kept in the log." (#1246)
- "Same content in two different Homes is not collapsed (visibility class boundary, ADR-0021 section 10)." (#1246)
- Identical means whitespace and case folding, ADR-0022 §5's one stated rule. Never a similarity score.
- A memory Michaël asked to remember stands for a captured one. This is about what is shown: no memory is removed.
- `remember` keeps its behaviour: whether it should reinforce an active twin goes with #829 (#1246).
- Nothing measurable inside the 2,500 ms of a start. No schema change, no facade change. `me-query` is #1243's.

## Evidence (production, read-only, counts only, 2026-12-25)

- 34,886 active memories. Compaction summaries aside, 199 groups of identical text in one Home hold 1,304 of them, the
  largest 98. All are captured final messages: no group holds a remembered memory, so #1246's own scenario has not
  happened yet. At least three groups need the folding (SQLite folds ASCII case only); the others are byte-identical.
- Blocks since 2026-12-10: 65 of 1,350 showed copies, up to 16 of one text, 794 of 10,150 items in all. 64 of the 65 are of
  one day (2026-12-22, 826 starts), and 8 of that day's 9 repeated texts are of one project. The texts are short: 17 to
  124 characters.
- Seeds: 91 of 1,105 held copies, and 30 were one text three times.
- Folding 80 memories of the mean size (1,321 bytes) takes 0.4 ms, of 28,000 bytes 7.6 ms, on the Mac mini. 80 is the most a
  start retrieves (20 + 60). The seed read folds more only in a Home that repeats itself: about 9 ms at its 1,024-row cap
  (2,047
  rows over its passes, at the mean size), while the largest group today is 98.

So the defect is real, rare and concentrated. The fix stays small: one function, one predicate, no setting.

## Decisions

1. **Which copy is shown.** Among the copies the block may offer (eligible, with evidence): a remembered one before a
   captured one, then the one with the newest date, the date the item shows (`t_valid`, else `t_created`). The newest and not
   the best ranked: identical texts rank almost equal, and with "A", then "not A", then "A" again, an "A" under its oldest
   date would read as the claim that was corrected.
2. **Where.** In the place of the best-ranked copy, so a text never loses its place because its newest copy ranked lower.
3. **Slots.** The two lanes are collapsed together, in one pass, before the general lane's 20 slots are counted: a general
   copy of a
   durable text takes no slot, and it still replaces the durable copy, in its place, when decision 1 prefers it.
4. **The log.** A copy left out has `left_out: "same text"` and `same_as: <the ID that stands for it>`. A copy that was
   already left out keeps its own reason (`below floor`, `below vector floor`, `no evidence`) and stands for nothing.
5. **The seed** skips a text it already holds of the same kind. Per kind, so that a captured copy never hides the remembered
   one from the seed, whose memories are exempt from the evidence rule.
6. **`forget` and folding.** `forget` retracts byte-identical copies with the one it names. A copy that differs in case or
   spacing stays, as today, and is shown at the next start. Accepted: two such texts were already two memories to `forget`.

## Implementation sequence

- [ ] **1. One item per text.** `crates/memory-engine-mcp/src/context/select.rs`, tests there and in
  `crates/memory-engine-mcp/tests/session_start.rs`.
  - Rule: `folded(text)` is its words split on whitespace, joined by one space, lowercased. A private function takes the
    offerable facts in rank order and returns one fact per `(scope_id, folded text)`, chosen and placed as decisions 1 and 2
    say, and the ID each other copy is stood for by. `select` runs it once, over the durable lane followed by the general
    lane, never
    lane by lane, then keeps the places the durable lane opened and the first 20 the general lane opened; `select_seed`
    runs it too, for the start served from its seed at the deadline. Both then
    write decision 4's two keys on the logged candidates. Final messages still come after remembered ones.
  - Red first, unit: `copies_of_one_text_are_offered_once_and_logged` (three copies that differ in case and spacing: one
    offered, three logged, two with `same_as`); `a_remembered_copy_stands_for_a_newer_captured_one`, the first in the
    general lane and the second in the durable one;
    `the_newest_copy_is_shown_in_the_place_of_the_best_ranked`, whose newest copy lies beyond the general slots;
    `copies_take_no_general_slot`; `a_seed_fallback_shows_a_text_once`.
  - Guards, green before and after: `one_text_in_two_homes_is_offered_twice`; `a_copy_without_evidence_stands_for_nothing` (a
    remembered copy with no evidence, a captured one with it); `near_identical_texts_are_both_offered`.
  - Red first, integration: `three_identical_remembers_are_one_item_and_three_logged_ids`. Three `remember` calls with one
    text from a session without a project, then a keyless start: one item, three candidates, two `same_as` naming the item
    shown.
    `the_room_of_copies_goes_to_other_memories`: ten long copies above other relevant memories, and the block shows those
    too.
  - `remembered_memories_come_first_each_group_in_rank_order` gives its two final messages one text: give them two.
  - Command: `cargo test -p memory-engine-mcp --all-features --lib context::select` and
    `cargo test -p memory-engine-mcp --all-features --test session_start`. Red before the change on the tests named, green
    after.
  - Commit: `fix(context): show memories of one text once in the session-start block`
- [ ] **2. Three different memories in the seed.** `Retrieval::seed` in `crates/memory-engine-mcp/src/context.rs`.
  - Rule: the `keep` predicate of `newest_facts_where` also refuses a fact whose `(kind, folded text)` another fact has
    already taken. It remembers which ID took each text, not only the text: the read widens by starting again from the
    newest, and the fact that took a text must be kept again. The predicate stays an `Fn` (a `RefCell` moved into it), so
    the facade does not change.
  - Cost: none without copies, since the read stops at three rows as today. With copies it widens (12 rows, 48, up to its
    1,024-row cap, logged as `capped`), as it does for short messages.
  - Red first: `the_seed_holds_three_different_texts` (`tests/session_start.rs`): the three newest share one text, two older
    ones differ; `settings.seed.facts` is the newest copy and the two others, and all three copies are still candidates. It
    needs a second pass of the read, so a predicate that remembers texts without their IDs fails it.
    `a_captured_copy_does_not_hide_the_remembered_one_from_the_seed`: three newer final messages and a
    remembered memory of one text, all at cosine -1 from the query. The remembered one is in the seed and is the one shown;
    before the change the three fill the seed and it is left out.
  - Command: as item 1, the integration line.
  - Commit: `fix(context): seed a session start with three different texts`
- [ ] **3. Documents.** No executable behaviour; see Documentation. Command: the Sphinx line of `AGENTS.md`, no warning.
  - Commit: `docs(context): describe how identical memories share one place`

## Documentation

- `docs/design/adr/0020-harness-neutral-lifecycle-api.md`: a short "#1246 amendment" (decisions 1 to 5 and why), one
  sentence in
  §10 "What the block holds", and the new exclusion with `same_as` in §9's candidate record.
- `docs/reference/mcp-server.md`: the same rule in "Session-start context"; `same text` and `same_as` in "Recall log".
- The module comment of `select.rs`. No plugin, operator or tool text changes.

## Testing

- Unit: the choice, place, slots and log keys, on facts built in memory.
- Integration: the real route over a real SQLite store with the mock embedder, as the other tests of `session_start.rs`.
- Mutants to try by hand, each must turn a test red: scope left out of the key; the lanes collapsed one by one; oldest
  copy instead of newest; slots counted before collapsing;
  the seed predicate without IDs; the seed predicate without the kind.
- End to end: N/A: the harness output format does not change. No benchmark: the cost is 0.4 ms, measured above.

## Verification

- While iterating: the two commands of item 1.
- Before READY: the `AGENTS.md` matrix, under the lane's build lock. Skipped, inputs untouched: the image build, the
  plugin gate, MSRV.
- After the release that carries it (the orchestrator's, on production, one read-only count): no row written since holds two
  items of one Home and one text, and rows with `same_as` exist once a project repeats itself. The merge does not wait for
  it.

## Resolution

Reviewer: agy (gemini-4-hydrogen-medium), one round, 2026-12-25. Every finding is resolved.

1. **High, the lanes must be collapsed together.** Accepted: the plan meant one pass and did not say so. Decision 3 and
   item 1 now do,
   `a_remembered_copy_stands_for_a_newer_captured_one` crosses the lanes, and collapsing lane by lane is a mutant.
2. **High, the test of the remembered copy in the seed was green before item 2.** Accepted: it now has three newer
   captured copies,
   which fill the seed before the change. The finding also says that two memories would not catch the predicate without the
   kind; they would (the remembered copy leaves the seed and has no evidence), and three still do.
3. **Low, two tests listed as red first are green before the change.** Accepted: they are listed as guards.
4. **Low, the seed read can fold up to 2,047 texts.** Accepted: Evidence states that bound and its cost, extrapolated from
   the measured rate.
